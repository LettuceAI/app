use std::str::FromStr;

use lettuce_companions::{
    CompanionConsolidationProposalCheckpoint, CompanionConsolidationRun,
    CompanionConsolidationRunRepository, CompanionConsolidationRunRepositoryError,
};
use lettuce_types::{
    CharacterId, ConversationId, JobId, OperationRecordId, Revision, TimestampMillis,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::{Database, decode_versioned, encode_versioned};

const RUN_FORMAT_VERSION: u32 = 1;
const PROPOSAL_FORMAT_VERSION: u32 = 1;

fn failure(error: impl std::fmt::Debug) -> CompanionConsolidationRunRepositoryError {
    CompanionConsolidationRunRepositoryError::Failure {
        reason: format!("{error:?}"),
    }
}

fn corrupt(error: impl std::fmt::Debug) -> CompanionConsolidationRunRepositoryError {
    CompanionConsolidationRunRepositoryError::Corrupt {
        reason: format!("{error:?}"),
    }
}

pub(crate) fn load_in(
    tx: &Transaction<'_>,
    job_id: JobId,
) -> Result<Option<CompanionConsolidationRun>, CompanionConsolidationRunRepositoryError> {
    let row = tx
        .query_row(
            "SELECT growth_job_id, conversation_id, character_id, operation_id,
                    expected_soul_revision, created_at, run_json,
                    proposal_checkpoint_json, reduced_at
               FROM companion_consolidation_runs WHERE job_id = ?1",
            [job_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                ))
            },
        )
        .optional()
        .map_err(corrupt)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut run = decode_versioned::<CompanionConsolidationRun>(&row.6, RUN_FORMAT_VERSION)
        .map_err(corrupt)?;
    let checkpoint = row
        .7
        .as_deref()
        .map(|payload| {
            decode_versioned::<CompanionConsolidationProposalCheckpoint>(
                payload,
                PROPOSAL_FORMAT_VERSION,
            )
            .map_err(corrupt)
        })
        .transpose()?;
    let expected_revision = u64::try_from(row.4)
        .ok()
        .filter(|revision| *revision > 0)
        .map(Revision::new)
        .ok_or_else(|| CompanionConsolidationRunRepositoryError::Corrupt {
            reason: "load in: a required value is missing".to_owned(),
        })?;
    if run.job_id != job_id
        || run.growth_job_id != JobId::from_str(&row.0).map_err(corrupt)?
        || run.conversation_id != ConversationId::from_str(&row.1).map_err(corrupt)?
        || run.character_id != CharacterId::from_str(&row.2).map_err(corrupt)?
        || run.operation_id != OperationRecordId::from_str(&row.3).map_err(corrupt)?
        || run.soul.revision != expected_revision
        || run.created_at != TimestampMillis::new(row.5)
        || checkpoint.as_ref().map(|value| value.reduced_at.get()) != row.8
        || run.proposal_checkpoint.is_some()
    {
        return Err(CompanionConsolidationRunRepositoryError::Corrupt {
            reason: "load in: stored data failed a consistency check".to_owned(),
        });
    }
    run.proposal_checkpoint = checkpoint;
    run.validate()
        .map_err(|error| CompanionConsolidationRunRepositoryError::Corrupt {
            reason: error.to_string(),
        })?;
    Ok(Some(run))
}

/// Writes a backed-up consolidation run with its proposal checkpoint.
pub(crate) fn insert_restored_in(
    tx: &Transaction<'_>,
    run: &CompanionConsolidationRun,
) -> Result<(), CompanionConsolidationRunRepositoryError> {
    let checkpoint = run.proposal_checkpoint.as_ref();
    let admitted = CompanionConsolidationRun {
        proposal_checkpoint: None,
        ..run.clone()
    };
    tx.execute(
        "INSERT INTO companion_consolidation_runs (
            job_id, growth_job_id, conversation_id, character_id, operation_id,
            expected_soul_revision, created_at, run_json, proposal_checkpoint_json, reduced_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            run.job_id.to_string(),
            run.growth_job_id.to_string(),
            run.conversation_id.to_string(),
            run.character_id.to_string(),
            run.operation_id.to_string(),
            i64::try_from(run.soul.revision.get()).map_err(failure)?,
            run.created_at.get(),
            encode_versioned(&admitted, RUN_FORMAT_VERSION).map_err(failure)?,
            checkpoint
                .map(|value| encode_versioned(value, PROPOSAL_FORMAT_VERSION).map_err(failure))
                .transpose()?,
            checkpoint.map(|value| value.reduced_at.get()),
        ],
    )
    .map_err(failure)?;
    Ok(())
}

impl CompanionConsolidationRunRepository for Database {
    fn admit_companion_consolidation_run(
        &self,
        run: CompanionConsolidationRun,
    ) -> Result<CompanionConsolidationRun, CompanionConsolidationRunRepositoryError> {
        run.validate()?;
        if run.proposal_checkpoint.is_some()
            || run.soul_conversation_id != Some(run.conversation_id)
        {
            return Err(CompanionConsolidationRunRepositoryError::Invalid {
                reason: "admit companion consolidation run: a value failed validation",
            });
        }
        let payload = encode_versioned(&run, RUN_FORMAT_VERSION).map_err(failure)?;
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failure)?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO companion_consolidation_runs (
                    job_id, growth_job_id, conversation_id, character_id, operation_id,
                    expected_soul_revision, created_at, run_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    run.job_id.to_string(),
                    run.growth_job_id.to_string(),
                    run.conversation_id.to_string(),
                    run.character_id.to_string(),
                    run.operation_id.to_string(),
                    i64::try_from(run.soul.revision.get()).map_err(failure)?,
                    run.created_at.get(),
                    payload,
                ],
            )
            .map_err(failure)?;
        let stored = load_in(&tx, run.job_id)?.ok_or_else(|| {
            CompanionConsolidationRunRepositoryError::Failure {
                reason: "admit companion consolidation run: a required value is missing".to_owned(),
            }
        })?;
        if inserted == 0 {
            let mut immutable = stored.clone();
            immutable.proposal_checkpoint = None;
            if immutable != run {
                return Err(CompanionConsolidationRunRepositoryError::Conflict);
            }
        }
        tx.commit().map_err(failure)?;
        Ok(stored)
    }

    fn load_companion_consolidation_run(
        &self,
        job_id: JobId,
    ) -> Result<CompanionConsolidationRun, CompanionConsolidationRunRepositoryError> {
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(failure)?;
        let run =
            load_in(&tx, job_id)?.ok_or(CompanionConsolidationRunRepositoryError::NotFound)?;
        tx.commit().map_err(failure)?;
        Ok(run)
    }

    fn load_companion_consolidation_run_for_growth(
        &self,
        growth_job_id: JobId,
    ) -> Result<CompanionConsolidationRun, CompanionConsolidationRunRepositoryError> {
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(failure)?;
        let job_id = tx
            .query_row(
                "SELECT job_id FROM companion_consolidation_runs WHERE growth_job_id = ?1",
                [growth_job_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(corrupt)?
            .ok_or(CompanionConsolidationRunRepositoryError::NotFound)
            .and_then(|id| JobId::from_str(&id).map_err(corrupt))?;
        let run = load_in(&tx, job_id)?.ok_or_else(|| {
            CompanionConsolidationRunRepositoryError::Corrupt {
                reason: "load companion consolidation run for growth: a required value is missing"
                    .to_owned(),
            }
        })?;
        tx.commit().map_err(failure)?;
        Ok(run)
    }

    fn commit_companion_consolidation_proposal(
        &self,
        job_id: JobId,
        checkpoint: CompanionConsolidationProposalCheckpoint,
    ) -> Result<CompanionConsolidationRun, CompanionConsolidationRunRepositoryError> {
        checkpoint.validate()?;
        let payload = encode_versioned(&checkpoint, PROPOSAL_FORMAT_VERSION).map_err(failure)?;
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failure)?;
        let current =
            load_in(&tx, job_id)?.ok_or(CompanionConsolidationRunRepositoryError::NotFound)?;
        if let Some(stored) = &current.proposal_checkpoint {
            if stored == &checkpoint {
                tx.commit().map_err(failure)?;
                return Ok(current);
            }
            return Err(CompanionConsolidationRunRepositoryError::Conflict);
        }
        let updated = tx
            .execute(
                "UPDATE companion_consolidation_runs
                    SET proposal_checkpoint_json = ?2, reduced_at = ?3
                  WHERE job_id = ?1 AND proposal_checkpoint_json IS NULL",
                params![job_id.to_string(), payload, checkpoint.reduced_at.get()],
            )
            .map_err(failure)?;
        if updated != 1 {
            return Err(CompanionConsolidationRunRepositoryError::Conflict);
        }
        let stored = load_in(&tx, job_id)?.ok_or_else(|| {
            CompanionConsolidationRunRepositoryError::Failure {
                reason: "commit companion consolidation proposal: a required value is missing"
                    .to_owned(),
            }
        })?;
        tx.commit().map_err(failure)?;
        Ok(stored)
    }
}

#[cfg(test)]
mod tests {
    use lettuce_companions::{
        CompanionConsolidationRun, CompanionConsolidationRunRepository,
        CompanionConsolidationRunRepositoryError, SoulFact, SoulOwner, SoulState,
    };
    use lettuce_types::{
        CharacterId, ConversationId, JobId, OperationRecordId, Revision, TimestampMillis,
    };

    use crate::Database;

    /// A run stored before every chat owned its Soul names no Soul chat: it still loads and acts on the Soul of the chat that started it. A new run without one is refused.
    #[test]
    fn a_run_stored_without_a_soul_chat_loads_and_acts_on_its_own_chat() {
        let database = Database::open_in_memory().expect("database");
        let facts = (0..lettuce_companions::CONSOLIDATION_THRESHOLD)
            .map(|index| -> SoulFact {
                serde_json::from_value(serde_json::json!({
                    "id": format!("habit-{index}"),
                    "category": "habits",
                    "value": format!("Habit {index}"),
                    "kind": "add",
                    "policy": "adaptive",
                    "slot": format!("habit-{index}"),
                    "validFrom": 1,
                    "createdAt": 1,
                }))
                .expect("soul fact")
            })
            .collect();
        let old = CompanionConsolidationRun {
            job_id: JobId::new(),
            growth_job_id: JobId::new(),
            conversation_id: ConversationId::new(),
            character_id: CharacterId::new(),
            profile: crate::memory::dynamic_memory_run_adapter::tests::profile(),
            companion_name: "Ada".into(),
            authored_soul: Default::default(),
            soul: SoulState {
                revision: Revision::INITIAL,
                facts,
            },
            operation_id: OperationRecordId::new(),
            created_at: TimestampMillis::new(5),
            proposal_checkpoint: None,
            soul_conversation_id: None,
        };
        assert!(matches!(
            database.admit_companion_consolidation_run(old.clone()),
            Err(CompanionConsolidationRunRepositoryError::Invalid { .. })
        ));
        let current = CompanionConsolidationRun {
            job_id: JobId::new(),
            growth_job_id: JobId::new(),
            operation_id: OperationRecordId::new(),
            soul_conversation_id: Some(old.conversation_id),
            ..old.clone()
        };
        {
            let mut connection = database.connection().expect("connection");
            // The rows a run hangs on are beside the point here.
            connection
                .pragma_update(None, "foreign_keys", false)
                .expect("foreign keys off");
            let tx = connection.transaction().expect("transaction");
            super::insert_restored_in(&tx, &old).expect("stored old run");
            super::insert_restored_in(&tx, &current).expect("stored current run");
            let stated: i64 = tx
                .query_row(
                    "SELECT count(*) FROM companion_consolidation_runs WHERE instr(run_json, 'soul_conversation_id') > 0",
                    [],
                    |row| row.get(0),
                )
                .expect("runs stating a soul chat");
            assert_eq!(stated, 1);
            tx.commit().expect("commit");
        }
        let chat = SoulOwner {
            character_id: old.character_id,
            conversation_id: old.conversation_id,
        };
        for run in [old, current] {
            let loaded = database
                .load_companion_consolidation_run(run.job_id)
                .expect("the stored run loads");
            assert_eq!(loaded, run);
            assert_eq!(loaded.soul_owner(), chat);
        }
    }
}
