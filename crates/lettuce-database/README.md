# lettuce-database

SQLite storage for the whole workspace: schema migrations, triggers, and synchronous repository implementations for every domain port.

This is the only crate that depends on SQLite (`rusqlite`). Callers never see connections, SQL, or row structs, only validated domain types. `lettuce-app` opens `Database` and runs all calls on its blocking worker pool.

## Connection and migrations

`Database` wraps a single mutex-guarded `rusqlite::Connection` with WAL mode, `synchronous=NORMAL`, foreign keys enabled, and a 5-second busy timeout. On open it rejects databases from newer schemas (`NewerSchema`), verifies FNV-1a checksums of all previously applied migrations (`MigrationChecksum`), applies pending migrations in one `BEGIN IMMEDIATE` transaction, seeds global settings, and restarts the sync journal if the sync schema fingerprint changed.

Existing files in `migrations/` are immutable: their exact bytes are checksummed on every open and verified in CI against `migrations/checksums.txt`. Never edit an old migration; always append a new consecutively numbered `.sql` file at the end of `MIGRATIONS`.

## Layout and conventions

- `lib.rs`, `change_signal.rs`: `Database` handle, migrations, settings, accounts/models, media catalog, and SQLite update/commit hooks for change feeds (`conversation_changes`, `message_signals`, `job_changes`, sync conflicts).
- `conversation/`, `memory/`, `companion/`: conversation launch/mutation kernel (`run_mutation`), queries, artifacts, dispatch checkpoints, tools, branch/perspective memory spaces, dynamic-memory runs and rewinds, companion Soul and message effect logs.
- `catalog/`, `lorebook/`, `media/`, `models/`: characters, personas, groups, prompts, lorebooks/bindings, Smart Creator, staged lorebooks, ASR/TTS/Whisper/image/LoRA/playground tables, and llama.cpp reports/metrics.
- `job_adapter.rs`, `usage_adapter.rs`: durable job store (reusing `lettuce-jobs`'s `InMemoryJobStore` rules per working set) and immutable usage/cost ledgers.
- `sync/`, `backup/`, `legacy/`, `purge/`: sync journal and snapshot codecs, backup export/restore writers, legacy import stages, and hard-delete/GC.

Queried and constrained fields live in normalized columns; extensible payloads use `{format_version, value}` JSON envelopes with `deny_unknown_fields`. Mutable aggregates use revision CAS inside `BEGIN IMMEDIATE` transactions, and immutable evidence tables (usage, dispatch checkpoints, apply receipts, sync journal) are protected by SQLite triggers outside authorized purges. Actual API keys never enter SQLite, only opaque `SecretRef` UUIDs.
