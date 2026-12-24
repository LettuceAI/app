use std::str::FromStr;

use lettuce_companions::{
    CompanionSoulWriterRoundCheckpoint, CompanionSoulWriterRun, CompanionSoulWriterRunRepository,
    CompanionSoulWriterRunRepositoryError,
};
use lettuce_types::{JobId, PromptDocumentId, RequestId, Revision, TimestampMillis};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::{Database, decode_versioned, encode_versioned};

const RUN_FORMAT_VERSION: u32 = 1;
const ROUNDS_FORMAT_VERSION: u32 = 1;

fn failure(error: impl std::fmt::Debug) -> CompanionSoulWriterRunRepositoryError {
    CompanionSoulWriterRunRepositoryError::Failure {
        reason: format!("{error:?}"),
    }
}

fn corrupt(error: impl std::fmt::Debug) -> CompanionSoulWriterRunRepositoryError {
    CompanionSoulWriterRunRepositoryError::Corrupt {
        reason: format!("{error:?}"),
    }
}

pub(crate) fn load_in(
    tx: &Transaction<'_>,
    request_id: RequestId,
) -> Result<Option<CompanionSoulWriterRun>, CompanionSoulWriterRunRepositoryError> {
    let row = tx
        .query_row(
            "SELECT job_id, prompt_id, prompt_revision, created_at, run_json, rounds_json
               FROM companion_soul_writer_runs WHERE request_id = ?1",
            [request_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .optional()
        .map_err(corrupt)?;
    let Some((job_id, prompt_id, prompt_revision, created_at, run_json, rounds_json)) = row else {
        return Ok(None);
    };
    let mut run = decode_versioned::<CompanionSoulWriterRun>(&run_json, RUN_FORMAT_VERSION)
        .map_err(corrupt)?;
    let rounds = decode_versioned::<Vec<CompanionSoulWriterRoundCheckpoint>>(
        &rounds_json,
        ROUNDS_FORMAT_VERSION,
    )
    .map_err(corrupt)?;
    let prompt_revision = u64::try_from(prompt_revision)
        .ok()
        .filter(|revision| *revision > 0)
        .map(Revision::new)
        .ok_or_else(|| CompanionSoulWriterRunRepositoryError::Corrupt {
            reason: "load in: a required value is missing".to_owned(),
        })?;
    if run.request_id != request_id
        || run.job_id != JobId::from_str(&job_id).map_err(corrupt)?
        || run.prompt_id != PromptDocumentId::from_str(&prompt_id).map_err(corrupt)?
        || run.prompt_revision != prompt_revision
        || run.created_at != TimestampMillis::new(created_at)
        || !run.rounds.is_empty()
    {
        return Err(CompanionSoulWriterRunRepositoryError::Corrupt {
            reason: "load in: stored data failed a consistency check".to_owned(),
        });
    }
    run.rounds = rounds;
    let run = run.carried_over();
    run.validate()
        .map_err(|error| CompanionSoulWriterRunRepositoryError::Corrupt {
            reason: error.to_string(),
        })?;
    Ok(Some(run))
}

/// Writes a backed-up soul-writer run with its committed rounds.
pub(crate) fn insert_restored_in(
    tx: &Transaction<'_>,
    run: &CompanionSoulWriterRun,
) -> Result<(), CompanionSoulWriterRunRepositoryError> {
    let admitted = CompanionSoulWriterRun {
        rounds: Vec::new(),
        ..run.clone()
    };
    tx.execute(
        "INSERT INTO companion_soul_writer_runs (
            request_id, job_id, prompt_id, prompt_revision, created_at, run_json, rounds_json, prompt_name
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run.request_id.to_string(),
            run.job_id.to_string(),
            run.prompt_id.to_string(),
            i64::try_from(run.prompt_revision.get()).map_err(failure)?,
            run.created_at.get(),
            encode_versioned(&admitted, RUN_FORMAT_VERSION).map_err(failure)?,
            encode_versioned(&run.rounds, ROUNDS_FORMAT_VERSION).map_err(failure)?,
            run.prompt_name,
        ],
    )
    .map_err(failure)?;
    Ok(())
}

impl CompanionSoulWriterRunRepository for Database {
    fn admit_companion_soul_writer_run(
        &self,
        run: CompanionSoulWriterRun,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError> {
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failure)?;
        let stored = admit_run_in(&tx, run)?;
        tx.commit().map_err(failure)?;
        Ok(stored)
    }

    fn load_companion_soul_writer_run(
        &self,
        request_id: RequestId,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError> {
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(failure)?;
        let run =
            load_in(&tx, request_id)?.ok_or(CompanionSoulWriterRunRepositoryError::NotFound)?;
        tx.commit().map_err(failure)?;
        Ok(run)
    }

    fn commit_companion_soul_writer_round(
        &self,
        request_id: RequestId,
        checkpoint: CompanionSoulWriterRoundCheckpoint,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError> {
        self.commit_soul_round(request_id, checkpoint, None)
    }

    fn commit_companion_soul_writer_round_for_job_attempt(
        &self,
        request_id: RequestId,
        checkpoint: CompanionSoulWriterRoundCheckpoint,
        job_attempt: Option<u32>,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError> {
        self.commit_soul_round(request_id, checkpoint, job_attempt)
    }
}

impl Database {
    fn commit_soul_round(
        &self,
        request_id: RequestId,
        checkpoint: CompanionSoulWriterRoundCheckpoint,
        job_attempt: Option<u32>,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError> {
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failure)?;
        let mut run =
            load_in(&tx, request_id)?.ok_or(CompanionSoulWriterRunRepositoryError::NotFound)?;
        if let Some(stored) = run.rounds.get(checkpoint.ordinal as usize) {
            if stored == &checkpoint {
                tx.commit().map_err(failure)?;
                return Ok(run);
            }
            return Err(CompanionSoulWriterRunRepositoryError::Conflict);
        }
        crate::job_adapter::ensure_job_attempt_in(
            &tx,
            run.job_id,
            job_attempt,
            checkpoint.reduced_at,
            false,
        )
        .map_err(|_| CompanionSoulWriterRunRepositoryError::Conflict)?;
        if checkpoint.ordinal as usize != run.rounds.len()
            || run.rounds.last().is_some_and(|round| round.completed)
        {
            return Err(CompanionSoulWriterRunRepositoryError::Conflict);
        }
        run.rounds.push(checkpoint);
        run.validate()?;
        let rounds_json = encode_versioned(&run.rounds, ROUNDS_FORMAT_VERSION).map_err(failure)?;
        let updated = tx
            .execute(
                "UPDATE companion_soul_writer_runs SET rounds_json = ?2
                  WHERE request_id = ?1",
                params![request_id.to_string(), rounds_json],
            )
            .map_err(failure)?;
        if updated != 1 {
            return Err(CompanionSoulWriterRunRepositoryError::Conflict);
        }
        tx.commit().map_err(failure)?;
        Ok(run)
    }
}

pub(crate) fn admit_run_in(
    tx: &Transaction<'_>,
    run: CompanionSoulWriterRun,
) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError> {
    run.validate()?;
    if !run.rounds.is_empty() {
        return Err(CompanionSoulWriterRunRepositoryError::Invalid {
            reason: "admit run in: a value failed validation",
        });
    }
    let run_json = encode_versioned(&run, RUN_FORMAT_VERSION).map_err(failure)?;
    let rounds_json = encode_versioned(&run.rounds, ROUNDS_FORMAT_VERSION).map_err(failure)?;
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO companion_soul_writer_runs (
                request_id, job_id, prompt_id, prompt_revision, created_at, run_json, rounds_json, prompt_name
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                run.request_id.to_string(),
                run.job_id.to_string(),
                run.prompt_id.to_string(),
                i64::try_from(run.prompt_revision.get()).map_err(failure)?,
                run.created_at.get(),
                run_json,
                rounds_json,
                run.prompt_name,
            ],
        )
        .map_err(failure)?;
    let stored = load_in(tx, run.request_id)?.ok_or_else(|| {
        CompanionSoulWriterRunRepositoryError::Failure {
            reason: "admit run in: a required value is missing".to_owned(),
        }
    })?;
    if inserted == 0 && stored != run {
        return Err(CompanionSoulWriterRunRepositoryError::Conflict);
    }
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use lettuce_companions::{
        CompanionSoulWriterRun, SoulWriterFallbackFormat, SoulWriterPromptValues,
        normalize_soul_writer_draft,
    };
    use lettuce_transfer::ProviderBackupSource;
    use lettuce_types::{JobId, PromptDocumentId, RequestId, Revision, TimestampMillis};
    use rusqlite::TransactionBehavior;

    use super::{admit_run_in, load_in};
    use crate::Database;

    #[test]
    fn a_run_stored_by_an_older_version_loads_translated_and_no_longer_blocks_a_backup() {
        let database = Database::open_in_memory().expect("database");
        let request_id = RequestId::new();
        let run = CompanionSoulWriterRun {
            request_id,
            job_id: JobId::new(),
            primary_profile: crate::memory::dynamic_memory_run_adapter::tests::profile(),
            fallback_profile: None,
            prompt_id: PromptDocumentId::new(),
            prompt_name: "Soul writer".to_owned(),
            prompt_revision: Revision::new(1),
            prompt_values: SoulWriterPromptValues {
                character_name: "Ada".to_owned(),
                character_definition: String::new(),
                character_description: String::new(),
                opening_context: String::new(),
                current_soul: String::new(),
                user_notes: String::new(),
                final_instruction: String::new(),
            },
            starting_draft: normalize_soul_writer_draft(None),
            fallback_format: SoulWriterFallbackFormat::Json,
            created_at: TimestampMillis::new(1),
            rounds: Vec::new(),
        };
        {
            let mut connection = database.connection().expect("connection");
            connection
                .execute_batch("PRAGMA foreign_keys = OFF")
                .expect("no job row in this test");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            admit_run_in(&tx, run).expect("admit");
            // The draft as versions before the four regulation choices stored it.
            tx.execute(
                "UPDATE companion_soul_writer_runs SET run_json = json_set(
                    run_json,
                    '$.value.starting_draft.soul.baselineAffect', json('{\"warmth\":0.6,\"trust\":0.0}'),
                    '$.value.starting_draft.soul.regulationStyle',
                    json('{\"suppression\":0.3,\"volatility\":0.7,\"recoverySpeed\":0.9,\"conflictAvoidance\":0.1,\"emotionalTransparency\":0.2,\"pride\":0.0}'))",
                [],
            )
            .expect("older draft");
            let loaded = load_in(&tx, request_id).expect("load").expect("run");
            assert_eq!(loaded.starting_draft["soul"].get("baselineAffect"), None);
            assert_eq!(
                loaded.starting_draft["soul"]["regulationStyle"],
                serde_json::json!({
                    "emotionRegulation": "fast",
                    "emotionality": "spirited",
                    "conflictBehavior": "stand_ground",
                    "openness": "standard"
                })
            );
            tx.commit().expect("commit");
        }
        let graph = database
            .read_provider_backup_graph()
            .expect("the backup reads the older run");
        assert_eq!(graph.companion_state.soul_writer_runs.len(), 1);
    }
}
