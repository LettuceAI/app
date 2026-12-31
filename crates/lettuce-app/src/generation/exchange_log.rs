use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use lettuce_network::{ExchangeRecorder, HttpExchange};
use lettuce_types::GenerationAttemptId;

const MAX_CALLS: usize = 50;
const MAX_RECORDED_BYTES: usize = 48 * 1024 * 1024;

/// The latest provider calls of this run of the app, kept in memory only.
#[derive(Debug, Default)]
pub(crate) struct ExchangeLog(Mutex<VecDeque<(GenerationAttemptId, Arc<ExchangeRecorder>)>>);

impl ExchangeLog {
    pub(crate) fn start(&self, attempt_id: GenerationAttemptId) -> Arc<ExchangeRecorder> {
        let recorder = Arc::new(ExchangeRecorder::default());
        let mut calls = self.calls();
        let mut recorded = calls
            .iter()
            .map(|(_, call)| call.recorded_bytes())
            .sum::<usize>();
        while calls.len() >= MAX_CALLS || recorded > MAX_RECORDED_BYTES {
            let Some((_, dropped)) = calls.pop_front() else {
                break;
            };
            recorded = recorded.saturating_sub(dropped.recorded_bytes());
        }
        calls.push_back((attempt_id, Arc::clone(&recorder)));
        recorder
    }

    pub(crate) fn clear(&self) {
        self.calls().clear();
    }

    pub(crate) fn of_attempt(&self, attempt_id: GenerationAttemptId) -> Vec<HttpExchange> {
        self.calls()
            .iter()
            .filter(|(id, _)| *id == attempt_id)
            .flat_map(|(_, call)| call.exchanges())
            .collect()
    }

    fn calls(&self) -> MutexGuard<'_, VecDeque<(GenerationAttemptId, Arc<ExchangeRecorder>)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_calls_are_kept() {
        let log = ExchangeLog::default();
        let first = GenerationAttemptId::new();
        log.start(first);
        for _ in 0..MAX_CALLS {
            log.start(GenerationAttemptId::new());
        }
        assert_eq!(log.calls().len(), MAX_CALLS);
        assert!(log.calls().iter().all(|(id, _)| *id != first));
        log.clear();
        assert!(log.calls().is_empty());
    }
}
