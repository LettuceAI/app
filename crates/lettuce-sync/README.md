# lettuce-sync

Device-to-device sync contracts: canonical changes, hybrid timestamps, causal frontiers, session handshake and limits, conflict records, and repository traits.

This crate does no networking or SQLite I/O. `lettuce-app` (`src/sync/`) handles PIN pairing, PAKE/ChaCha20-Poly1305 transport, framing, and phase coordinators; `lettuce-database` (`src/sync/`) implements the journal, state scanning, and snapshot materialization.

Sync exchanges complete, versioned domain snapshots rather than raw SQLite pages so peers never depend on each other's schema layout.

## Changes and scanning

A `CanonicalChange` (`change.rs`) is an immutable record with `(origin_device, origin_sequence)` (gapless per device), `HybridTimestamp`, `CausalFrontier`, `SyncEntity` `(kind, id)`, `ChangeOperation` (`Insert`, `Update`, `Delete`), optional `CanonicalPayload` (schema, version, JSON bytes, BLAKE3 hash, up to 256 MiB), and a `fingerprint` covering all of it. `LocalChangeJournal` relays changes from all known origins in causal order (up to 256 changes / 16 MiB per batch).

At session start, `journal_current_state` diffs every synced entity against its latest journaled snapshot in dependency order (`SCANNED_CODECS`), stamping changes with the content's last-modified time rather than session time. Dirty-tracking triggers (`sync_conversation_marks`, `sync_deleted_entities`) avoid rescanning unchanged chats and preserve delete times. When `current_sync_schema_fingerprint()` changes across builds, the journal resets under a fresh device ID while carrying forward live deletes and unresolved conflicts.

## Sessions and conflicts

A session runs four phases:
1. Hello (`session.rs`): checks matching app version, `SYNC_PROTOCOL_VERSION`, and schema fingerprint, then takes the smaller transfer limits.
2. Changes (`incoming.rs`): exchanges `SyncChangeBatch` frames until both sides are `Quiescent`. Changes with missing dependencies defer into `sync_deferred_changes` instead of blocking the batch.
3. Media (`media.rs`): pages through deferred `media.asset` changes and transfers missing blobs by BLAKE3 hash in 1 MiB chunks.
4. Secrets (`secrets.rs`): exchanges referenced API-key inventories and fetches missing or newer values over the encrypted channel directly into the native secret store.

Concurrent edits settle by last writer wins on `(HybridTimestamp, origin_device, origin_sequence, change_id)`, with untouched seeds losing to edited snapshots. Characters, personas, lorebooks, prompts, and the default persona expose a conflict-resolution inbox. Deletes win unless the receiver has unseen local edits to the entity or its children, in which case the entity is re-journaled observing the delete. Concurrent chat replies to the same parent message keep the lower message ID on the main path and deterministically copy the losing chain into a fork branch (or root fork conversation if empty) with a fork notice.
