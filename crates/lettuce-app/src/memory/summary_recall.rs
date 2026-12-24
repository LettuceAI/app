use std::collections::HashMap;

use lettuce_embeddings::{
    EmbeddingDimensions, EmbeddingRequest, EmbeddingVector, SimilarityCalibration,
    SummaryUnitEmbeddingRepository,
};
use lettuce_jobs::handle::CancellationToken;
use lettuce_memory::{
    MemorySummaryUnit, MemorySummaryUnitKind, MemorySummaryUnitRepository, MemorySummaryUnitScope,
};
use lettuce_types::{MemorySummaryUnitId, TimestampMillis};

use crate::{EmbeddingGenerationError, MemoryEmbeddingEngine};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecalledSummary {
    pub unit_id: MemorySummaryUnitId,
    pub text: String,
    pub time_start: Option<TimestampMillis>,
    pub time_end: Option<TimestampMillis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SummaryRecallError {
    Cancelled,
    EmbeddingUnavailable,
    Storage,
}

/// The texts embedded for one unit: the whole trimmed text, then each sentence
/// when the text has more than one.
pub(crate) fn recall_chunks(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let sentences = split_sentences(trimmed);
    let mut chunks = Vec::with_capacity(if sentences.len() > 1 {
        1 + sentences.len()
    } else {
        1
    });
    chunks.push(trimmed.to_owned());
    if sentences.len() > 1 {
        chunks.extend(sentences);
    }
    chunks
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut iter = text.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        let next_idx = idx + ch.len_utf8();
        let split_here = if ch == '\n' || ch == '\r' || matches!(ch, '。' | '！' | '？') {
            true
        } else if matches!(ch, '.' | '!' | '?' | '…') {
            iter.peek().is_some_and(|&(_, next)| next.is_whitespace())
        } else {
            false
        };
        if split_here {
            let segment = text[start..next_idx].trim();
            if !segment.is_empty() {
                sentences.push(segment.to_owned());
            }
            start = next_idx;
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail.to_owned());
    }
    sentences
}

pub(crate) struct SummaryRecallParams<'a> {
    pub scope: MemorySummaryUnitScope,
    pub query: &'a str,
    pub chapter_summaries_enabled: bool,
    pub summary_recall_enabled: bool,
    pub token_budget: u32,
    pub temporal_range: Option<(TimestampMillis, TimestampMillis)>,
    pub persist_vectors: bool,
    pub now: TimestampMillis,
}

/// Recalls folded archived summary units matching `query` up to `token_budget`.
/// Requires Eidos 2 (`v6`) or Eidos 2 Pro (`v6-pro`), using their trained
/// summary grounding thresholds to suppress neutral turns.
pub(crate) fn recall_summary_archive<E, R>(
    engine: &E,
    repository: &R,
    params: &SummaryRecallParams<'_>,
    cancellation: &CancellationToken,
) -> Result<Vec<RecalledSummary>, SummaryRecallError>
where
    E: MemoryEmbeddingEngine + ?Sized,
    R: MemorySummaryUnitRepository + SummaryUnitEmbeddingRepository + ?Sized,
{
    if !params.chapter_summaries_enabled
        || !params.summary_recall_enabled
        || params.token_budget == 0
        || params.query.trim().is_empty()
    {
        return Ok(Vec::new());
    }

    let thresholds = engine.summary_recall_thresholds();
    let engine_unavailable = thresholds.is_none() && engine.source_revision().is_empty();
    if thresholds.is_none() && !engine_unavailable {
        return Ok(Vec::new());
    }

    let candidates: Vec<MemorySummaryUnit> = repository
        .recallable_summary_units(params.scope)
        .map_err(|_| SummaryRecallError::Storage)?
        .into_iter()
        .filter(|unit| unit.kind != MemorySummaryUnitKind::Reset && !unit.text.trim().is_empty())
        .filter(|unit| match params.temporal_range {
            None => true,
            Some((range_start, range_end)) => match (unit.time_start, unit.time_end) {
                (Some(start), Some(end)) => start < range_end && end >= range_start,
                _ => false,
            },
        })
        .collect();

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let Some((unit_threshold, chunk_threshold)) = thresholds else {
        if !params.persist_vectors || engine.requires_model() {
            return Err(SummaryRecallError::EmbeddingUnavailable);
        }
        tracing::warn!("summary archive recall embedding is unavailable");
        return Ok(Vec::new());
    };

    let source_revision = engine.source_revision();
    let dimensions = engine.dimensions();
    let stored = repository
        .list_summary_unit_vectors(
            params.scope.space_id,
            params.scope.conversation_id,
            params.scope.branch_id,
            source_revision,
            dimensions,
        )
        .map_err(|_| SummaryRecallError::Storage)?;
    let mut vectors_by_unit: HashMap<MemorySummaryUnitId, Vec<EmbeddingVector>> = stored
        .into_iter()
        .map(|entry| (entry.unit_id, entry.vectors))
        .collect();

    for unit in &candidates {
        if vectors_by_unit.contains_key(&unit.id) {
            continue;
        }
        let chunks = recall_chunks(&unit.text);
        if chunks.is_empty() {
            continue;
        }
        let mut embedded = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            match engine.embed_memory(&EmbeddingRequest::document(chunk, dimensions), cancellation)
            {
                Ok(vector) => embedded.push(vector),
                Err(EmbeddingGenerationError::Cancelled) => {
                    return Err(SummaryRecallError::Cancelled);
                }
                Err(EmbeddingGenerationError::Unavailable)
                    if !params.persist_vectors || engine.requires_model() =>
                {
                    return Err(SummaryRecallError::EmbeddingUnavailable);
                }
                Err(EmbeddingGenerationError::Unavailable) => {
                    tracing::warn!("summary archive recall embedding is unavailable");
                    return Ok(Vec::new());
                }
            }
        }
        if params.persist_vectors {
            repository
                .put_summary_unit_vectors(
                    unit.id,
                    source_revision,
                    dimensions,
                    &embedded,
                    params.now,
                )
                .map_err(|_| SummaryRecallError::Storage)?;
        }
        vectors_by_unit.insert(unit.id, embedded);
    }

    let query_vector = match engine.embed_memory(
        &EmbeddingRequest::query(params.query.to_owned(), dimensions),
        cancellation,
    ) {
        Ok(vector) => vector,
        Err(EmbeddingGenerationError::Cancelled) => return Err(SummaryRecallError::Cancelled),
        Err(EmbeddingGenerationError::Unavailable)
            if !params.persist_vectors || engine.requires_model() =>
        {
            return Err(SummaryRecallError::EmbeddingUnavailable);
        }
        Err(EmbeddingGenerationError::Unavailable) => {
            tracing::warn!("summary archive recall query embedding is unavailable");
            return Ok(Vec::new());
        }
    };

    let calibration = engine.calibration();
    let mut scored: Vec<(f32, &MemorySummaryUnit)> = Vec::new();
    for unit in &candidates {
        let Some(chunk_vectors) = vectors_by_unit.get(&unit.id) else {
            continue;
        };
        let Some((best_score, passed_gate)) = score_unit(
            &query_vector,
            chunk_vectors,
            dimensions,
            &calibration,
            unit_threshold,
            chunk_threshold,
            params.temporal_range.is_some(),
        ) else {
            continue;
        };
        if passed_gate {
            scored.push((best_score, unit));
        }
    }

    scored.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .total_cmp(left_score)
            .then_with(|| left.window_start.cmp(&right.window_start))
            .then_with(|| left.id.cmp(&right.id))
    });

    let mut remaining = u64::from(params.token_budget);
    let mut chosen: Vec<&MemorySummaryUnit> = Vec::new();
    for (_, unit) in scored {
        let cost = u64::from(unit.token_count);
        if cost <= remaining {
            remaining -= cost;
            chosen.push(unit);
        }
    }

    chosen.sort_by(|left, right| {
        left.window_start
            .cmp(&right.window_start)
            .then_with(|| left.window_end.cmp(&right.window_end))
            .then_with(|| left.id.cmp(&right.id))
    });

    Ok(chosen
        .into_iter()
        .map(|unit| RecalledSummary {
            unit_id: unit.id,
            text: unit.text.clone(),
            time_start: unit.time_start,
            time_end: unit.time_end,
        })
        .collect())
}

fn raw_cosine(left: &[f32], right: &[f32]) -> Option<f32> {
    if left.len() != right.len() || left.is_empty() {
        return None;
    }
    let (mut dot, mut norm_l, mut norm_r) = (0.0f64, 0.0f64, 0.0f64);
    for (&a, &b) in left.iter().zip(right.iter()) {
        if !a.is_finite() || !b.is_finite() {
            return None;
        }
        let a = f64::from(a);
        let b = f64::from(b);
        dot += a * b;
        norm_l += a * a;
        norm_r += b * b;
    }
    if norm_l == 0.0 || norm_r == 0.0 {
        return Some(0.0);
    }
    Some((dot / (norm_l.sqrt() * norm_r.sqrt())) as f32)
}

fn score_unit(
    query: &EmbeddingVector,
    chunk_vectors: &[EmbeddingVector],
    dimensions: EmbeddingDimensions,
    calibration: &SimilarityCalibration,
    unit_threshold: f32,
    chunk_threshold: f32,
    temporal: bool,
) -> Option<(f32, bool)> {
    let mut best_score: Option<f32> = None;
    let mut passed = temporal;
    for (index, chunk) in chunk_vectors.iter().enumerate() {
        let Some(raw) = raw_cosine(&query.values, &chunk.values) else {
            continue;
        };
        let shown = calibration.score(raw, dimensions);
        if !shown.is_finite() {
            continue;
        }
        let threshold = if index == 0 {
            unit_threshold
        } else {
            chunk_threshold
        };
        if shown >= threshold {
            passed = true;
        }
        best_score = Some(best_score.map_or(shown, |current| current.max(shown)));
    }
    best_score.map(|score| (score, passed))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use lettuce_embeddings::{
        EmbeddingDimensions, EmbeddingProjectionError, EmbeddingPurpose, EmbeddingRequest,
        EmbeddingVector, SummaryUnitEmbeddingRepository, SummaryUnitVectors,
    };
    use lettuce_jobs::handle::CancellationToken;
    use lettuce_memory::{
        MemoryOrigin, MemoryRepositoryError, MemorySummaryUnit, MemorySummaryUnitKind,
        MemorySummaryUnitRepository, MemorySummaryUnitScope, NewMemorySummaryUnit,
    };
    use lettuce_types::{
        ConversationBranchId, ConversationId, DynamicMemoryRunId, MemorySpaceId,
        MemorySummaryUnitId, TimestampMillis,
    };

    use super::{SummaryRecallError, SummaryRecallParams, recall_chunks, recall_summary_archive};
    use crate::{EmbeddingGenerationError, MemoryEmbeddingEngine};

    #[test]
    fn recall_chunks_splits_multilingual_sentences_and_keeps_single_sentence_unsplit() {
        assert_eq!(
            recall_chunks("  Elara hid the sword. She swore an oath! Did anyone see?  "),
            vec![
                "Elara hid the sword. She swore an oath! Did anyone see?",
                "Elara hid the sword.",
                "She swore an oath!",
                "Did anyone see?",
            ]
        );
        assert_eq!(
            recall_chunks("月が明るい。風が冷たい！帰ろう？"),
            vec![
                "月が明るい。風が冷たい！帰ろう？",
                "月が明るい。",
                "風が冷たい！",
                "帰ろう？",
            ]
        );
        assert_eq!(
            recall_chunks("First line\nSecond line"),
            vec!["First line\nSecond line", "First line", "Second line"]
        );
        assert_eq!(
            recall_chunks("Only one sentence."),
            vec!["Only one sentence."]
        );
        assert_eq!(
            recall_chunks("Wait… Then she ran."),
            vec!["Wait… Then she ran.", "Wait…", "Then she ran."]
        );
        assert!(recall_chunks("   ").is_empty());
    }

    struct FakeRecallEngine {
        revision: &'static str,
        thresholds: Option<(f32, f32)>,
        vectors: HashMap<String, Vec<f32>>,
        calls: AtomicUsize,
        recorded_kinds: Mutex<Vec<(EmbeddingPurpose, String)>>,
        unavailable: bool,
        required: bool,
    }

    impl FakeRecallEngine {
        fn new(
            revision: &'static str,
            thresholds: Option<(f32, f32)>,
            vectors: HashMap<String, Vec<f32>>,
        ) -> Self {
            Self {
                revision,
                thresholds,
                vectors,
                calls: AtomicUsize::new(0),
                recorded_kinds: Mutex::new(Vec::new()),
                unavailable: false,
                required: false,
            }
        }
    }

    impl MemoryEmbeddingEngine for FakeRecallEngine {
        fn source_revision(&self) -> &str {
            self.revision
        }

        fn dimensions(&self) -> EmbeddingDimensions {
            EmbeddingDimensions::D64
        }

        fn summary_recall_thresholds(&self) -> Option<(f32, f32)> {
            self.thresholds
        }

        fn count_tokens(&self, _text: &str) -> Result<u32, EmbeddingGenerationError> {
            Ok(10)
        }

        fn embed_memory(
            &self,
            request: &EmbeddingRequest,
            cancellation: &CancellationToken,
        ) -> Result<EmbeddingVector, EmbeddingGenerationError> {
            if cancellation.is_cancelled() {
                return Err(EmbeddingGenerationError::Cancelled);
            }
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.recorded_kinds
                .lock()
                .expect("kinds")
                .push((request.purpose, request.text.clone()));
            if self.unavailable {
                return Err(EmbeddingGenerationError::Unavailable);
            }
            let values = self.vectors.get(&request.text).cloned().unwrap_or_else(|| {
                let mut v = vec![0.0; 64];
                v[63] = 1.0;
                v
            });
            Ok(EmbeddingVector {
                source_revision: self.revision.to_owned(),
                values,
            })
        }

        fn requires_model(&self) -> bool {
            self.required
        }
    }

    struct FakeRecallRepo {
        units: Vec<MemorySummaryUnit>,
        stored: Mutex<HashMap<MemorySummaryUnitId, Vec<EmbeddingVector>>>,
    }

    impl MemorySummaryUnitRepository for FakeRecallRepo {
        fn active_summary_units(
            &self,
            _scope: MemorySummaryUnitScope,
            _current_run_id: Option<DynamicMemoryRunId>,
        ) -> Result<Vec<MemorySummaryUnit>, MemoryRepositoryError> {
            Ok(Vec::new())
        }

        fn insert_summary_unit(
            &self,
            _unit: NewMemorySummaryUnit,
            _inputs: &[MemorySummaryUnitId],
        ) -> Result<MemorySummaryUnit, MemoryRepositoryError> {
            unreachable!()
        }

        fn summary_units_created_by(
            &self,
            _run_id: DynamicMemoryRunId,
        ) -> Result<Vec<(MemorySummaryUnit, u32)>, MemoryRepositoryError> {
            Ok(Vec::new())
        }

        fn summary_unit(
            &self,
            _unit_id: MemorySummaryUnitId,
        ) -> Result<Option<MemorySummaryUnit>, MemoryRepositoryError> {
            Ok(None)
        }

        fn summary_unit_inputs(
            &self,
            _unit_id: MemorySummaryUnitId,
        ) -> Result<Vec<MemorySummaryUnit>, MemoryRepositoryError> {
            Ok(Vec::new())
        }

        fn delete_uncheckpointed_summary_units(
            &self,
            _run_id: DynamicMemoryRunId,
        ) -> Result<(), MemoryRepositoryError> {
            Ok(())
        }

        fn recallable_summary_units(
            &self,
            _scope: MemorySummaryUnitScope,
        ) -> Result<Vec<MemorySummaryUnit>, MemoryRepositoryError> {
            Ok(self.units.clone())
        }

        fn summary_unit_input_count(
            &self,
            _unit_id: MemorySummaryUnitId,
        ) -> Result<u32, MemoryRepositoryError> {
            Ok(0)
        }
    }

    impl SummaryUnitEmbeddingRepository for FakeRecallRepo {
        fn list_summary_unit_vectors(
            &self,
            _space_id: MemorySpaceId,
            _conversation_id: ConversationId,
            _branch_id: ConversationBranchId,
            _source_revision: &str,
            _dimensions: EmbeddingDimensions,
        ) -> Result<Vec<SummaryUnitVectors>, EmbeddingProjectionError> {
            Ok(self
                .stored
                .lock()
                .expect("stored")
                .iter()
                .map(|(&unit_id, vectors)| SummaryUnitVectors {
                    unit_id,
                    vectors: vectors.clone(),
                })
                .collect())
        }

        fn put_summary_unit_vectors(
            &self,
            unit_id: MemorySummaryUnitId,
            _source_revision: &str,
            _dimensions: EmbeddingDimensions,
            vectors: &[EmbeddingVector],
            _at: TimestampMillis,
        ) -> Result<(), EmbeddingProjectionError> {
            self.stored
                .lock()
                .expect("stored")
                .insert(unit_id, vectors.to_vec());
            Ok(())
        }
    }

    fn unit(
        scope: MemorySummaryUnitScope,
        window: (u64, u64),
        text: &str,
        tokens: u32,
        time: Option<(i64, i64)>,
    ) -> MemorySummaryUnit {
        MemorySummaryUnit {
            id: MemorySummaryUnitId::new(),
            scope,
            created_by_run_id: DynamicMemoryRunId::new(),
            kind: MemorySummaryUnitKind::Cycle,
            level: 0,
            origin: MemoryOrigin::Model,
            window_start: window.0,
            window_end: window.1,
            time_start: time.map(|(s, _)| TimestampMillis::new(s)),
            time_end: time.map(|(_, e)| TimestampMillis::new(e)),
            text: text.to_owned(),
            token_count: tokens,
            created_at: TimestampMillis::new(1),
        }
    }

    fn basis(axis: usize, cosine: f32) -> Vec<f32> {
        let mut v = vec![0.0; 64];
        v[0] = cosine;
        v[axis] = (1.0 - cosine * cosine).max(0.0).sqrt();
        v
    }

    fn scope() -> MemorySummaryUnitScope {
        MemorySummaryUnitScope {
            space_id: MemorySpaceId::new(),
            conversation_id: ConversationId::new(),
            branch_id: ConversationBranchId::new(),
        }
    }

    #[test]
    fn recall_requires_v6_model_and_both_toggles() {
        let scope = scope();
        let u = unit(scope, (0, 10), "Blood oath at the mill.", 40, None);
        let repo = FakeRecallRepo {
            units: vec![u],
            stored: Mutex::new(HashMap::new()),
        };
        let v5_engine = FakeRecallEngine::new("v5", None, HashMap::new());
        let params = SummaryRecallParams {
            scope,
            query: "blood oath",
            chapter_summaries_enabled: true,
            summary_recall_enabled: true,
            token_budget: 200,
            temporal_range: None,
            persist_vectors: true,
            now: TimestampMillis::new(10),
        };
        assert!(
            recall_summary_archive(&v5_engine, &repo, &params, &CancellationToken::new())
                .expect("v5 skipped")
                .is_empty()
        );
        assert_eq!(v5_engine.calls.load(Ordering::Relaxed), 0);

        let v6_engine = FakeRecallEngine::new("v6", Some((0.50, 0.525)), HashMap::new());
        let recall_off = SummaryRecallParams {
            summary_recall_enabled: false,
            ..params
        };
        assert!(
            recall_summary_archive(&v6_engine, &repo, &recall_off, &CancellationToken::new())
                .expect("recall off")
                .is_empty()
        );
        let chapters_off = SummaryRecallParams {
            chapter_summaries_enabled: false,
            ..params
        };
        assert!(
            recall_summary_archive(&v6_engine, &repo, &chapters_off, &CancellationToken::new())
                .expect("chapters off")
                .is_empty()
        );
        assert_eq!(v6_engine.calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn recall_uses_asymmetric_requests_best_chunk_score_distinct_thresholds_budget_skip_and_chronology()
     {
        let scope = scope();
        let older = unit(
            scope,
            (0, 10),
            "Walked to the harbor. Swore a blood oath.",
            60,
            Some((100, 200)),
        );
        let too_big = unit(
            scope,
            (10, 20),
            "Huge chapter detail.",
            130,
            Some((200, 300)),
        );
        let newer = unit(
            scope,
            (20, 30),
            "Hid the sword in the well.",
            50,
            Some((300, 400)),
        );
        let unit_pass = unit(
            scope,
            (30, 40),
            "Single whole unit match.",
            10,
            Some((400, 500)),
        );
        let chunk_fail = unit(
            scope,
            (40, 50),
            "Quiet evening. Faint echo.",
            10,
            Some((500, 600)),
        );
        let unranged = unit(scope, (50, 60), "Unranged archived note.", 10, None);

        let mut vectors = HashMap::new();
        vectors.insert("query".to_owned(), basis(1, 1.0));
        vectors.insert(older.text.clone(), basis(2, 0.30));
        vectors.insert("Walked to the harbor.".to_owned(), basis(3, 0.20));
        vectors.insert("Swore a blood oath.".to_owned(), basis(4, 0.85));
        vectors.insert(too_big.text.clone(), basis(5, 0.95));
        vectors.insert(newer.text.clone(), basis(6, 0.70));
        vectors.insert(unit_pass.text.clone(), basis(7, 0.51));
        vectors.insert(chunk_fail.text.clone(), basis(8, 0.20));
        vectors.insert("Quiet evening.".to_owned(), basis(9, 0.10));
        vectors.insert("Faint echo.".to_owned(), basis(10, 0.51));
        vectors.insert(unranged.text.clone(), basis(11, 0.10));

        let repo = FakeRecallRepo {
            units: vec![
                older.clone(),
                too_big.clone(),
                newer.clone(),
                unit_pass.clone(),
                chunk_fail.clone(),
                unranged.clone(),
            ],
            stored: Mutex::new(HashMap::new()),
        };
        let engine = FakeRecallEngine::new("v6", Some((0.50, 0.525)), vectors);
        let params = SummaryRecallParams {
            scope,
            query: "query",
            chapter_summaries_enabled: true,
            summary_recall_enabled: true,
            token_budget: 120,
            temporal_range: None,
            persist_vectors: true,
            now: TimestampMillis::new(10),
        };

        let recalled = recall_summary_archive(&engine, &repo, &params, &CancellationToken::new())
            .expect("recall");
        assert_eq!(
            recalled.iter().map(|r| r.unit_id).collect::<Vec<_>>(),
            vec![older.id, newer.id, unit_pass.id]
        );
        let recorded = engine.recorded_kinds.lock().expect("kinds");
        assert_eq!(
            recorded.last(),
            Some(&(EmbeddingPurpose::Query, "query".to_owned()))
        );
        assert!(
            recorded[..recorded.len() - 1]
                .iter()
                .all(|(kind, _)| *kind == EmbeddingPurpose::Document)
        );
        drop(recorded);

        let before = engine.calls.load(Ordering::Relaxed);
        let recalled_again =
            recall_summary_archive(&engine, &repo, &params, &CancellationToken::new())
                .expect("cached recall");
        assert_eq!(engine.calls.load(Ordering::Relaxed) - before, 1);
        assert_eq!(recalled_again, recalled);

        let temporal = SummaryRecallParams {
            token_budget: 300,
            temporal_range: Some((TimestampMillis::new(150), TimestampMillis::new(350))),
            ..params
        };
        let recalled_t =
            recall_summary_archive(&engine, &repo, &temporal, &CancellationToken::new())
                .expect("temporal recall");
        assert_eq!(
            recalled_t.iter().map(|r| r.unit_id).collect::<Vec<_>>(),
            vec![older.id, too_big.id, newer.id]
        );
    }

    #[test]
    fn recall_preview_embeds_without_storing_and_maps_unavailable_and_cancelled() {
        let scope = scope();
        let u = unit(scope, (0, 10), "One sentence.", 20, None);
        let mut vectors = HashMap::new();
        vectors.insert("q".to_owned(), basis(1, 1.0));
        vectors.insert(u.text.clone(), basis(2, 0.90));
        let repo = FakeRecallRepo {
            units: vec![u.clone()],
            stored: Mutex::new(HashMap::new()),
        };
        let engine = FakeRecallEngine::new("v6", Some((0.50, 0.525)), vectors);
        let preview = SummaryRecallParams {
            scope,
            query: "q",
            chapter_summaries_enabled: true,
            summary_recall_enabled: true,
            token_budget: 100,
            temporal_range: None,
            persist_vectors: false,
            now: TimestampMillis::new(10),
        };
        let recalled = recall_summary_archive(&engine, &repo, &preview, &CancellationToken::new())
            .expect("preview recall");
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].unit_id, u.id);
        assert!(repo.stored.lock().expect("stored").is_empty());

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            recall_summary_archive(&engine, &repo, &preview, &cancelled),
            Err(SummaryRecallError::Cancelled)
        );

        let mut unavail_optional = FakeRecallEngine::new("", None, HashMap::new());
        unavail_optional.unavailable = true;
        unavail_optional.required = false;
        assert_eq!(
            recall_summary_archive(
                &unavail_optional,
                &repo,
                &preview,
                &CancellationToken::new()
            ),
            Err(SummaryRecallError::EmbeddingUnavailable)
        );
        let with_work = SummaryRecallParams {
            persist_vectors: true,
            ..preview
        };
        assert!(
            recall_summary_archive(
                &unavail_optional,
                &repo,
                &with_work,
                &CancellationToken::new()
            )
            .expect("optional unavailable returns empty")
            .is_empty()
        );

        let mut unavail_required = FakeRecallEngine::new("", None, HashMap::new());
        unavail_required.unavailable = true;
        unavail_required.required = true;
        assert_eq!(
            recall_summary_archive(
                &unavail_required,
                &repo,
                &with_work,
                &CancellationToken::new()
            ),
            Err(SummaryRecallError::EmbeddingUnavailable)
        );
    }
}
