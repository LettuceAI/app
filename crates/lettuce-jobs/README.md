# lettuce-jobs

Lifecycle state machine for background work: job specs, leases, progress, cancellation, parent/child dependencies, crash recovery, retention, and per-job event logs.

This crate has no idea what any job actually does. Domain inputs and results are referenced via opaque `OutcomeRef`s; executors live in `lettuce-app` and SQLite storage in `lettuce-database`.

`InMemoryJobStore` holds the transition rules and doubles as the rule engine for SQLite: `lettuce-database` loads the records an operation touches via `restore_working_set`, runs the transition in memory, and writes back what changed.

Jobs move from `Queued` through `Claimed`, `Running`, optional `CancellationRequested` / `CleaningUp`, to an immutable terminal state (`Succeeded`, `Failed`, `Cancelled`, `Interrupted`). Every transition updates the snapshot and appends a gapless `JobEventEnvelope` together.

- `create_or_get` enforces idempotency keys (same key + same spec replays; different spec returns `IdempotencyConflict`).
- `claim_next` picks the highest-priority queued job whose `ResourceClass`es are available, increments `attempt`, and issues a lease (`ClaimRef`). Post-claim mutations fail on stale or expired leases.
- `CancellationPolicy` (`Cooperative`, `UntilIrreversibleStage`, `NotCancellable`) controls whether cancellation is allowed; in-process executors watch `CancellationToken` on `JobHandle` to abort blocked I/O.
- `expired_claims` and startup `orphaned_claims` settle or requeue abandoned leases according to `RecoveryPolicy`. `prune` removes old terminal job graphs without touching domain outcomes.
- `JobCatalog` provides paginated listing (`list_jobs`) and a monotonic change feed (`job_changes_since`).

Because job snapshots and events cross IPC, `SafeLabel`, `SubjectId`, and `IdempotencyKey` are bounded machine strings and never carry prompts, paths, or credentials.
