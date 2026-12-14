# lettuce-database

The SQLite storage of the app: the schema and its migrations, and one adapter per repository port that the domain crates define. It is the only crate that depends on SQLite.

Domain crates own their rules and describe persistence as synchronous repository traits (`ConversationRepository`, `MemoryRepository`, `JobStore`, `LocalChangeJournal` and the rest, about ninety in all). This crate implements all of them on a single `Database` value and keeps the storage representation private: callers get validated domain values, never a connection, a row type or SQL. It does not decide policy. It does, however, enforce the invariants that must hold on disk regardless of which code path writes, with CAS checks in the adapters and triggers in the schema.

- `lettuce-app` opens the `Database`, passes it to services as the repository for each port, and runs every call on its database worker thread, not on the UI or async runtime threads.
- `lettuce-transfer` defines the backup and legacy-import documents that the backup, restore and legacy adapters read and write.
- `lettuce-sync` defines the journal and snapshot contracts the sync adapters implement; its README describes the whole sync design, including the parts that live here.

## Structure

| Path | What it holds |
| --- | --- |
| `lib.rs` | `Database`, migrations, settings, provider accounts, model profiles, media blobs and assets |
| `change_signal.rs` | The commit-hook signal that tells listeners which change feeds (jobs, conversations) a committed transaction wrote |
| `conversation/` | Creator, mutation kernel and mutations, queries, artifacts, dispatch checkpoints, tools, companion state, chat import, historical writer |
| `memory/` | Memory spaces, summaries, embeddings, dynamic-memory runs and rewinds, consolidation runs, scheduled notes |
| `companion/` | Soul state, growth runs, Soul-writer runs |
| `catalog/` | Characters, personas, groups, prompts, creation helper workflows, character and persona files |
| `lorebook/` | Lorebooks and bindings, entry and keyword runs, staged lorebook projects |
| `media/` | Transcriptions, ASR learning, TTS configuration and syntheses, Whisper manifests, image generations, LoRA library, playground history |
| `models/` | Local llama.cpp reports and metrics, model lookup, model path relocation, device-local carry-over |
| `job_adapter.rs`, `usage_adapter.rs` | The durable job store and its `JobCatalog` read model (filtered listing, change feed over the `job_changes` positions), the usage ledger and cost bases |
| `sync/` | Journal, state scan, incoming changes, conflicts, per-domain snapshot codecs, secret versions |
| `backup/` | Backup export source, restore admission, restore writer |
| `legacy/` | Legacy database preflight and documents, import admission and stages, backup of import evidence |
| `purge/` | Hard delete of conversations and characters, media garbage collection |

## The Database handle

`Database` owns one `rusqlite` connection behind a mutex. Opening it:

1. refuses a file that already holds a migration this build does not know (`NewerSchema`), before any pragma touches it;
2. enables foreign keys and a five-second busy timeout, and for files WAL with `synchronous=NORMAL`;
3. applies pending migrations in one immediate transaction, checking the FNV-1a checksum of every applied one (`MigrationChecksum` on mismatch);
4. seeds the settings singleton;
5. restarts the sync journal if its schema fingerprint changed (see lettuce-sync).

A single serialized connection keeps the transaction story simple: every adapter method opens its own transaction, usually `BEGIN IMMEDIATE` so reads that decide a write cannot race with another writer. Possession of `Database` is a trusted composition capability. Ordinary repository traits expose artifact references only; the ports that can read protected bytes (trusted transfer, provider replay) are separate traits the app wires deliberately.

If foreign key enforcement cannot be restored after a purge, the handle refuses every later call with `ForeignKeysLost` until it is reopened.

## Migrations

The initial migrations establish each domain's tables, triggers and indexes. Later migrations append changes to that schema:

| # | Domain |
| --- | --- |
| 1 | Foundation: settings, device settings and UI state, provider accounts, model profiles, jobs and job events, media blobs, legacy import runs and evidence, purge bookkeeping |
| 2 | Media assets, legacy media completions, media GC candidates |
| 3 | Characters, media, scenes, variants, starters |
| 4 | Personas and the default persona |
| 5 | Groups, members, starting scenes |
| 6 | Prompt documents, lorebooks, owner bindings, legacy graph and provider results |
| 7 | Stable keys for built-in prompt entries |
| 8 | Conversations: participants, settings, branches, messages, revisions, candidates, turns, attempts, tools, checkpoints, artifacts, media refs, operations, outbox, dispatch checkpoints |
| 9 | Memory spaces and items, summaries, embeddings, retrieval receipts, dynamic-memory approvals and runs |
| 10 | Usage events, job inference usage, cost bases, legacy usage records |
| 11 | Creation helper workflows, lorebook runs and staged projects, apply receipts |
| 12 | Companion Soul, growth, consolidation and Soul-writer runs, scheduled notes |
| 25 | Group time awareness and character-notes switches, a per-chat character-notes override, group scheduled notes |
| 13 | Companion relationships, sessions, continuity, turn effects, suffix rewinds and the ones a delete-after still owes, memory pools |
| 14 | Speech transcriptions |
| 15 | Installed Whisper models |
| 16 | ASR vocabulary, corrections, ignored suggestions, voice examples |
| 17 | Audio providers, user voices, discovered voices |
| 18 | Speech syntheses |
| 19 | Sync journal, frontiers, incoming batches, conflicts, deferred changes, marks, forks |
| 20 | Backup restore admissions |
| 21 | llama.cpp runtime reports and generation metrics |
| 22 | Image generations, LoRA library, playground history |
| 23 | Group appearance field inheritance |

The app is used with persistent databases. Existing migration files are immutable, including comments and whitespace: their exact bytes are checksummed on every open. Every schema change must be a new, consecutively numbered SQL file registered at the end of `MIGRATIONS`. Append its checksum to `migrations/checksums.txt`; never replace an existing checksum entry. The checksum snapshot test runs in CI and rejects changes to the registered migration history.

Opening an existing database automatically applies only pending migrations in one transaction. Keep existing data intact and test a populated file from the preceding schema through upgrade and repeated startup. A failed migration rolls back. A checksum mismatch still stops startup; it must not be repaired by overwriting the recorded checksum or replaying an old migration. If an incompatible historical build needs support, add an explicit, tested upgrade from that known schema.

## Storage conventions

Terminal usage snapshots use nullable scalar columns in the usage migration. A presence flag distinguishes an older record with no snapshot from a snapshot whose fields are all unknown. Snapshot metadata, counters and event identity are inserted together, remain immutable, and are carried by the same historical usage writer used for backup and synchronization.

Backup usage retains the original conversation id after a conversation is purged. Restore validates those detached events, inserts them with the historical usage writer and retains their cost bases. It suspends the attempt-admission trigger only inside the restore transaction and restores the exact trigger before commit; any failure rolls back both the data and the trigger.

Historical Continue turns are inserted with their recorded input as the temporary branch head, including an inherited fork head. Once the history is inserted, the saved final heads are restored. Rewound history therefore follows the same admission constraints without losing hidden messages or changing the restored branch state.

Job usage stores optional admission and response snapshots in its existing versioned documents. Admission fields cannot contain a result; settlement may add result fields but cannot change admitted names or attribution, and the snapshot response id must agree with the response itself. Reads and backup validation enforce the same domain check.

The same few patterns run through every adapter:

- Normalized rows for anything queried or constrained; versioned JSON envelopes (`{format_version, value}`, unknown fields rejected) for values that are meant to be extensible, such as prompt conditions, settings payloads, run documents and outbox events. When a row has both, the scalar columns are projections of the document and are checked against it on every write and read.
- Aggregates change under revision compare-and-swap. A stale revision is a conflict, never a partial write.
- Operations that may be retried carry an operation id or request hash. An exact retry returns the stored result; the same id with different input conflicts.
- Evidence is immutable. Usage events, dispatch checkpoints, run documents, apply receipts, import evidence and journal rows are insert-only, and triggers reject `UPDATE` and `DELETE` on them. The only way such rows go is a purge (below).
- Triggers restate the invariants the domain already checks: legal state transitions, topology, ownership, settle-once. A trigger abort that names a known invariant maps to `Conflict`; anything else is a storage fault.
Library repositories expose one search path using an opaque `(key, id)` cursor. A shared encoder and decoder bind the entity, search options and sort to that cursor. Character, persona and group search accept creation, update and normalized-name order. Pagination does not retain a snapshot, so later writes can move rows between pages.
- Secrets are never stored. Provider rows hold opaque `SecretRef` values and secret owner ids; the values live in the native secret store behind `lettuce_settings::SecretStore`.

## Settings, providers and models

`app_settings` is a singleton row with a versioned payload plus typed foreign-key columns for the selections that must follow a deleted row: the default model and prompt, the dynamic-memory model and the group speaker model. Selection setters (`set_default_prompt_document` and friends) are narrow CAS updates under the settings revision; a missing target fails as `InvalidData` through the foreign key. Deleting a model profile clears every foreign-key route to it and the model selections inside the payload (help me reply, lorebook generator, image features) in the same transaction. Device settings and UI state are separate rows that never sync.

Provider accounts store a strictly decoded, versioned `ProviderConfig` (only the fields of its variant are accepted) and model profiles their versioned config. Global model settings are stored as NULL when empty.

## Authored catalog

Characters, personas, groups, prompt documents and lorebooks are each stored as one aggregate: the root row, ordered children and media associations are read and written together, every read rebuilds and validates the complete value, and the adapter owns child identity, ordering, revisions and timestamps. Prompt and lorebook JSON (conditions, payloads, provenance) is strictly versioned. Lorebook bindings to characters, personas and groups use the owner's revision as their CAS token and follow the latest lorebook revision; an archived book stays readable through its bindings. Personas keep a singleton default under its own revision.

Built-in prompt entries carry a nullable stable key with a partial per-prompt unique index and strict non-blank, bounded checks. Reconciling the built-in catalog matches entries by key, so ids and entry history survive catalog refreshes, and ordinary user drafts cannot forge a key.

Group tables never mention conversations; a group's members, presentation assets and optional starting scene form the aggregate.

## Media

Media has two layers. `media_blobs` is the physical, content-addressed catalog: registration validates that the metadata fits SQLite, the first metadata registered for a hash is kept, and deduplication never changes the separate operational `BlobState`. `media_assets` is the logical catalog: each asset names a ready blob, a kind, a retention class and redacted, versioned provenance, and changes under revision CAS. Rows that reference media do so through typed media-ref tables with foreign keys, so the schema knows who holds an asset.

## Conversations

The conversation schema (migration 8) stores the `lettuce-conversations` aggregate fully normalized. Durable history is restrict-owned, and composite foreign keys keep every child scoped to its conversation and turn. Global id indexes serve recovery lookups without weakening that ownership. Triggers enforce target and input coherence of turns, retry-source ownership, group speaker ownership, pairing of each setting's value with its provenance, branch and message topology, contiguous checkpoint sequences, settle-once attempts, and immutable operations and outbox events.

### Creation

`conversation_creator` consumes a `PreparedConversationLaunch` in one transaction: it stages the snapshot artifacts, inserts the conversation, participants, settings, root branch, the initial scene and starter messages with their origin rows, the memory space (or pool membership) when memory is on, the create operation and the `conversation_created` outbox event. Origin rows are attribution; storage never interprets artifact bytes. The companion launch adapter seeds the companion session and relationship rows and the continuity episode in the same transaction, so a seed failure rolls back the whole launch, and replay checks the same frozen initial-state hash.

### The mutation kernel

Every other conversation mutation runs through `run_mutation` in `conversation_mutation_kernel.rs`, which fixes the order:

1. Open an immediate transaction.
2. Look up the operation record for the conversation, operation kind and idempotency key. A hit with the same request digest replays: the stored operation and outbox rows are returned and the value is rehydrated from current state, without running the body. A hit with a different digest is a conflict.
3. Run the body: CAS the conversation revision, refuse a tombstoned conversation, stage the writes and describe the outbox events. An archived conversation takes every mutation; the user writes (send, added user message, continue, regenerate, retry) set it back to active in the same transaction and stage the same `ConversationLifecycleChanged` event an explicit restore records, so a failed write leaves it archived.
4. Insert the operation record, whose scalar result columns are projections of the stored reference.
5. Allocate contiguous per-conversation outbox sequences and append the events.
6. Commit.

A continuation may start from a fresh branch's inherited fork message. The turn input triggers check the effective head, and its message foreign key stays scoped to the conversation so the parent-owned fork point is valid.

The generation-begin family adds its own rule: a conversation holds at most one live turn, so a second begin while one is unsettled conflicts. Turn idempotency keys are prefixed with the operation kind, since send, continue, regenerate and retry share one unique index. `append_event` is shaped differently: it carries no conversation revision, so it checks the lifecycle, appends the checkpoint and leaves the revision and outbox alone. `latest_checkpoint_sequence` returns the highest stored sequence for an exact turn and attempt (none before the first append), and the insert trigger remains the authority on contiguity. Every turn status change is checked against the domain transition table before SQL runs, and again by the trigger.

Some mutations carry more:

- Preparation writes the turn's model, prompt and memory fields and its ordered lorebook attribution rows. It checks job ownership, the preparing state and revisions first, verifies the model artifact's stored reference, digest and attachment to the conversation (missing, foreign or forged artifacts cannot become provenance), and rolls everything back if one attribution insert fails. Group preparation takes the speaker from an explicit director target, a stored mention or automatic decision, or the original author of a regenerated reply, and fails before writing when a multi-character turn has no speaker. Recovery may reuse a matching preparation under a child attempt.
- Prepared companion sends and continuations reuse the send and continue transactions: the user message, turn, attempt, companion session and relationship revisions, operation and outbox commit together, and a stale state CAS or hook failure rolls the send back. Only dynamic-memory companion sends create the hidden turn-owned effect seed (relationship columns, three emotion-delta vectors, ordered signal changes); continuations use the zero-delta seed. Finalization creates the processing effect in the same transaction; failure or cancellation removes an unconsumed seed, and interrupted recovery keeps it for the same turn.
- In a companion direct chat, new user and assistant messages take their effective time from the conversation's companion clock. A finalized turn event reports the stored message time, so a regenerated reply keeps its original time.
- `add_participant` inserts a group member at the next ordinal with its `member_snapshot_json`, staging and attaching the snapshot artifacts in the same transaction, or enables the row the character kept; a character with a row that the command does not name, or a new character without a snapshot, conflicts. `update_participant_policy` writes every listed participant and, when it takes ownership of the member list, muted flags or member models, sets the matching `*_overridden` settings column (creating the settings row if needed, bumping its revision and adding `SettingsChanged`). Both emit `ParticipantPolicyChanged` per participant and bump the conversation.
- Participant rules read the effective participants in the mutation's own transaction (`effective_participants_in`: the conversation's rows for what it owns, the group's current `group_members` for what it follows, the launch values when the group is gone, through `lettuce_conversations::effective_participants`). `update_participant_policy` and `add_participant` refuse a change that leaves no enabled, unmuted character (`require_active_member`), so a concurrent group edit is seen at commit; a begin with a forced speaker that is not an enabled member (a retry checks the forced speaker it copies) is `Invalid` naming `generation_turn.forced_speaker`; an add that takes over the member list writes the other participants' enabled flags from the group's members read in its transaction; speaker decisions (`resolve_group_speaker` and LLM speaker settlement) need an enabled member and, unless explicit, an unmuted one.
- A memory job that ends failed, cancelled or interrupted settles its attempt that is still created or processing in the same transaction (cancelled, or interrupted for a failed or interrupted job), so no live attempt outlives its job; `settle_memory_attempts_of_ended_jobs` settles one left from before for a conversation.

### Dispatch checkpoints and tools

`generation_initial_dispatches` holds one row per running prepared attempt, bound to its job, the request fingerprint and the job usage event that keeps the raw dispatch evidence. The row stores the versioned provider-neutral request without the stream sink; reads recompute its fingerprint, and an exact attempt-owned lookup serves restart and child recovery without touching mutable preparation inputs. Admission needs a running turn and attempt with a resolved model, the attached job, matching prepared model and attributions, an existing job and no tool executions yet. Settlement is the only permitted update: it writes the versioned result once, requires settled job usage that agrees with it (including the provider response id), verifies conversation-retained replay artifacts and records them in `generation_initial_replay_refs` so orphan cleanup keeps them. Exact settlement replays; changed results conflict; SQL updates or deletes of admitted rows, including replacing the request, are rejected.

`generation_speaker_dispatches` does the same for LLM speaker selection: admission needs the attempt preparing at `SelectingSpeaker`, settlement needs terminal job inference evidence and an enabled, unmuted chosen participant, and the row keeps the fingerprint, the usage event id and the decision, so a reopened process replays the selection without another provider call; `attempt_speaker_inference` reads the row by attempt without a request fingerprint. Settlement attaches the decision's model snapshot to the conversation.

`tool_executions` rows live under the exact conversation, turn and attempt that requested them. Request identity and input are immutable, provider call ids are unique within an attempt, state changes use revision CAS and terminal states cannot regress. A multi-call response is inserted in one immediate transaction, so an ordinal or provider-id collision cannot leave half a round; a later round compare-and-appends at the expected ordinal. Batch transitions require one attempt owner and advance every expected revision or none.

### Artifacts

Snapshot and provider replay bytes live in private artifact tables (`conversation_snapshot_artifacts`, `conversation_replay_artifacts`). Conversation rows store references, and the artifact store verifies immutable metadata and payload digests before any read or trusted transfer. The provider replay port materializes only fully matched references for exact provider-native continuation.

### Reads

`conversation_query` is read-only and snapshot-consistent: it owns the SQL projections, cursor decoding and the conversion of rows into validated domain values. `LiveTurnReader` lists unsettled turns across conversations for job recovery.

`ConversationOverviewReader` serves the conversation list and chat screens. `overview_page` pages conversations like `ConversationReader::page` and, in the same read transaction, adds each one's conversation row with participants and current settings (without the artifact verification of a full aggregate read), its newest visible non-system message on the active branch (timeline pages are scanned newest first until one is found) and the count of visible non-system messages on that branch, counted for the whole page in one recursive query over the branch ancestry. `ConversationQuery` filters by lifecycle (none lists active and archived, never tombstoned), kind, character and source group; the WHERE clause is built from the filters present so the partial expression indexes `conversations_direct_character_idx` and `conversations_group_source_idx` over the source id in `kind_json` serve the character and group filters, and the cursor scope includes the filters. `latest_per_character` and `latest_per_group` page the newest non-tombstoned conversation of every character or group, walking the update-time index and skipping a row when the same source has a newer one (an index probe per row). `live_turn` names a conversation's oldest unsettled turn, and `candidate_counts` counts the reply candidates of the listed messages.

`conversation_launch_intents` keeps the digest of the launch request a conversation was created with (written in the create transaction when the launch carries one, read by `ConversationLaunchIntentReader`, removed by the purge), so a launch under the same key can be compared without re-preparing it.

`conversation_changes` is the conversation change feed: triggers on `conversations` move a conversation's single row to a new AUTOINCREMENT position on every insert and update (every mutation bumps the row, so messages, settings, lifecycle and title changes all count) and leave a `removed` row when a purge deletes it. `ConversationChangeFeed` reads the latest position and the changes after one. `change_signal.rs` watches the feed tables with the update hook, reports the feeds a transaction wrote from the commit hook and forgets them on rollback, so `on_conversation_change` and `on_job_change` listeners hear only committed changes.

`scene_image_follow_ups` keeps the scene image a chat render asks for, with the cast it depicts as JSON (`cast_json`, migration 24; null is the message's own cast). Its target is exactly one owning generated candidate or native starter revision, checked by foreign keys and an exclusive target constraint. Finalization writes a candidate's own follow-up without replacing another variant's prompt or state. State transitions use compare-and-set and publish `message_signals`; image attachment receipts reuse conversation operation tokens. Follow-ups are included in full backups and remain device-local for sync. A starter attachment admitted before a later edit retains a historical revision without changing the later active render.

`job_details` stores application-defined job inputs, results and failures, while `job_operations` binds a client operation key to its canonical request digest and existing job identity. `admit_job_with_detail` commits job creation, detail and operation receipt together. Manual scene-image admission includes the frozen render follow-up and generation request in that transaction. Both generic tables are backed up. Conversation purge refuses live related feature jobs and removes their terminal details and receipts with the conversation's scene follow-ups and image requests.

`message_signals` is the message change feed beside it: one row per (kind, conversation, message), moved to a new AUTOINCREMENT position each time it happens, written by triggers when a companion turn effect leaves `processing` and when a scene image follow-up is written, changed or deleted. The change signal treats it as part of the conversation feed, so `on_conversation_change` listeners hear it, and `ConversationChangeFeed::message_signals_since` reads it; the purge deletes a conversation's rows.

The shared-message check that keeps a delete from changing another branch (`suffix_shared_with_other_branches` and the in-transaction `any_on_other_branches`) walks the ancestry of every other active branch, so it costs O(branches × depth); a delete-after runs it twice, once in the coordinator's pre-scan and once as the guard inside the tombstone transaction. Triggers on `dynamic_memory_pending_suffix_rewinds` record the conversation in `conversation_changes`, so recording or clearing a failed owed rewind reaches the change feed.

### Historical conversations

`conversation_history_writer` inserts a finished conversation with its own ids and timestamps, for backup restore and legacy import. Rows go in the order the migration 8 triggers require; each turn walks the shortest legal path of the transition graph instead of being inserted terminal; the create operation and its outbox event come last so later live mutations see a normal conversation. Legacy import generates the create operation; restore writes the exported operations and events exactly. The writer also creates the conversation's own memory space (or restores it with its id, revision, items, summary and embedding projections, after the messages the summary cites), creates or joins its companion pool, creates the companion session state and writes its continuity episode. Turns targeting one message are inserted in input order. Candidate media refs are written active.

## Memory

Items and own/inherited summaries preserve user, model and import provenance. A user summary has no source window; model and imported summary coverage remains strictly validated.

Memory item categories are nullable and preserve all twelve roleplay and companion values. SQL rejects unknown category strings; adapters never replace null or companion categories with `other`.

Migration 9 stores `lettuce-memory`'s model: revisioned memory spaces with typed, ordered items (six-digit `short_id` unique per space, source attribution with role, model-observed times with `turn` precision, user-observed times with `user` precision, supersession links), the cumulative summary with its ordered source-message cursor, and the dynamic-memory run graph. The table checks distinguish a user date without a source from a model date that requires a source message and role. Copies keep user dates when the source message is absent from the copied timeline.

### Own spaces and companion pools

Own memory bindings carry the conversation and branch (`conversation_memory_spaces` with `pooled = 0`). Launch, historical import and sync root creation bind the initial own space to the root branch explicitly. The composite branch foreign key is deferred so the binding and branch can be inserted in either order within one transaction; an unresolved or foreign branch rejects the commit. A conversation always uses its own space: `memory_adapter::branch_space_id_in` resolves the requested branch's `pooled = 0` binding and nothing else. A companion character can still have a pool (`companion_memory_pools`), but only group chats read it and write back to it, following the character's stored `share_memory_across_chats` value. A new 1:1 companion chat gets no pool binding. The `pooled = 1` rows of chats created before migration 0065 stay in place because retrieval accesses and summaries reference them, but nothing resolves through them; that migration copied the pool's memories into the own space of every such chat. Memory progress such a chat took over (`memory_synced_cursors`) is cut back, not dropped, when messages are deleted or a run is rewound, and a value reported by another device never lowers it. Backups export a pool once with its members in `shared_conversation_ids` and each own space separately.

Branch creation and its own-memory seed share the conversation mutation transaction. Explicit forks, descendant-delete forks and shared-message delete forks use `memory_branch_adapter::seed_branch_space_in`: settled windows on the parent path supply checkpoint summaries, the first window beyond the fork or still unsettled supplies its starting snapshot, and otherwise the parent own space supplies current items. Items receive new ids, their supersession links are remapped, and matching embedding projections are copied. Queued jobs without run rows have no state to undo. Conflict forks use branch-derived space and item ids on every device; received user forks create an empty own space for subsequent item sync. A pool binding remains per conversation, while every fork retains its own seeded space for later sharing changes.

The summary row is per space and records the conversation that wrote it. `summary_cursor` gives each conversation its own cursor within one read transaction: its own summary window; when another pool member wrote the summary, the end of its latest settled run that no later rewind of its own invalidated (only runs with a succeeded attempt count); with no summary, 0. A run's summary checkpoint becomes the space's summary when its attempt succeeds or only its tools phase fails, not when it is cancelled; a later rewind of the conversation or a newer checkpoint that already wrote the summary skips the write. When the current summary came from a run without a succeeded attempt, the owner's cursor stays at its latest succeeded run, so a retry reprocesses the window.

### Writes

The item set changes only through `compare_and_apply`: one immediate transaction compares the space revision, replaces the complete item set and bumps the revision once, so a stale or failed memory round cannot partly alter a snapshot. Change sets and synced items keep the stored token count of an item whose text they leave unchanged, so a recount needs no revision bump and an older snapshot cannot restore the old count.

Retrieval access has its own immutable receipt per generation attempt: the transaction checks conversation, attempt, space, revision and every selected active memory, promotes cold items and bumps access counts, records which items were cold before, and advances the memory root once. A matching retry returns the recorded revision without touching the items again.

### Embeddings

Embedding projections are rebuildable derived data: ready vectors as little-endian f32 BLOBs, or repair-needed rows without one. Reads join the exact live memory id and text, so a stale projection cannot affect similarity, and unchanged projections survive an item-set CAS without their BLOBs being rewritten. Repair queries also produce work for live items that have no projection, which closes the window between committing memory and storing its derived data. `put_ready` writes a vector only while the memory still has the embedded text (`Superseded` otherwise), and `put_reembedded` also stores the recounted token count under the same check.

### Runs

A dynamic-memory run is not a conversation turn and creates no turn or message. Its immutable row binds the conversation, branch and memory space and freezes the complete starting snapshot, ordered source messages with roles, effective times and the revision or candidate each rendered, the summary interval and half-open window, the resolved inference profile, time awareness, whether supersession is on, the structured fallback format and the tool contract. Admission applies the optional cycle-start change through the same memory CAS in the transaction that inserts the run, then requires the stored space to equal the run's `starting_memory`; a stale change conflicts and inserts no run.

Attempts move through `created`, `processing` and a terminal state by CAS. Rounds and calls keep their exact provider-neutral request context, bounded usage and protected replay references. Recovery interrupts the parent and copies its round and call evidence and settled results into one processing child. Background tool outcomes commit per round in the same transaction as the memory CAS; a stale revision rolls back without results and an exact retry returns the original settlement. The single pre-round summary checkpoint stores the summary, token count, request context, usage, provider request id and root-revision transition in the same transaction as the summary cursor CAS. Ownership guards keep a foreign conversation, branch, space or source message out of a run; own-space runs must match the branch binding, while a conversation pool accepts its branches.

The ask-first state stores the prompt baseline and pending or skipped state per conversation: repeating discovery at the same unsummarized count is a no-op, skipping clears pending but keeps the baseline, a later full interval advances the prompt count, and admitting an automatic or approved forced job clears the row.

### Rewinds

`dynamic_memory_rewind_adapter` undoes, latest first, only the tool results of the conversation's first invalid run and its later runs (`undo_runs`), then restores the summary without a second root revision bump, clears pending approval, invalidates the named companion effects and records an immutable receipt for exact retries. Decay, retrieval access, user edits and, in a pool, the other members' memories stay; a pool keeps its summary while an own space takes the prior run's summary. A hard-deleted memory it restores gets a fresh short id when its old one has been taken. Rewinds, the prior-summary search and the run cursor look only at runs of the space the rewind touches, so own-space runs and pool runs never undo each other. Effect invalidation is an overlay, so terminal effect evidence is never rewritten.

## Companions

- Soul (migration 12): character-scoped state keyed by `(character_id, scope)`, where an empty scope is the shared Soul and a conversation id is that conversation's own. Facts, ordered source memory ids and supersession evidence are normalized, not stored as a JSON authority. `SoulChangeSet`s apply under revision CAS with an immutable receipt. Creating a companion character seeds its Soul root and authored facts in the character transaction; roleplay characters get none. A 1:1 companion chat gets its own Soul at launch from the authored settings (`ensure_chat_soul_in`), and a copy with the same companion takes the source chat's Soul along (`copy_chat_soul_in`). The empty scope is read and written by group chats only.
- Runs: one growth run per durable job and memory run, freezing the memory attempt, profile, prompt inputs, evidence, Soul snapshot and a deterministic apply id, with one immutable reduced-proposal checkpoint; one consolidation run per succeeded growth job, freezing the post-growth Soul revision; Soul-writer preview runs by request id with ordered primary and fallback round checkpoints, which never touch Soul state.
- State (migrations 13, 55 to 66): `companion_session_states` registers a 1:1 companion chat (companion, persona, start hash). Its emotion and relationship live in `companion_message_effects`, one row per message with the state before, the delta and the state after; a chat without a row is at its companion's baseline. `companion_relationship_states` (per character and persona) is written and read by group chats only. Migration 65 is a Rust step (`companion_chat_state_migration`) that handed every existing 1:1 chat the relationship, Soul and pool memory it shared until then; migration 66 drops the session row's link to the shared relationship and the per-chat relationship table.
- Continuity: a fresh direct companion launch closes the prior open episode for the character and persona and links the next one; replay leaves the sequence unchanged.
- Turn effects: drafts become processing effects at finalization and settle as ready or failed with typed memory ids, the source-message window and bounded summary data. Terminal effects are immutable.
- Scheduled notes: character-scoped, companion owners only, listed in `available_at`, id order, idempotent delete.
- Group scheduled notes (`group_scheduled_notes`): group-scoped with a JSON list of the character ids that see them, listed in `available_at`, id order, idempotent delete. A write needs the group and every listed character to be a current member. They cascade with the group, travel in backups and sync as the `group_note` kind.

## Creation helper and lorebook runs

Smart Creator's workspace read returns workflow, proposals, dialogue, job snapshots, generated images and apply identity from one SQLite read transaction. Turns keep their attachments in `inputs_json` and image tool results live in `creation_generated_images` (migrations 36 and 37); both travel with backups, and the session's image set (uploads, generated images, draft avatars) is what tool calls may name. `ApiOperationTransaction` can create a workflow, append a validated user edit/review, enqueue the job and first turn/attempt together, and stage the existing character/persona apply alongside its API operation receipt. Edits and admissions reject active attempts or applied workflows. Reconciliation closes attempts whose host jobs stopped; a cancelled Creator job cannot settle a new draft. These operations reuse the existing creation and job tables and backup records without a schema migration.

Lorebook apply receipts store the destination id and name at apply time without a foreign key to the lorebook. The original receipt replays after source deletion, and restore can insert it without the source book. Workflow and proposal ownership and receipt immutability remain enforced.

Migration 11 stores creation-helper workflows: the target and its expected authored revision, user turns before inference, and an immutable ordered proposal lineage, with stage and current-proposal changes under revision CAS. A workflow may leave the confirmation stage again, but once an apply receipt exists it is closed: triggers and the adapter refuse further turns, attempts, recoveries, proposals and settlements. Apply is refused while an attempt on the current proposal is created or running. Tool calls must match a declared name and version, except undeclared tools, which are admitted at version 1 and answered as unknown.

Apply is the helper's only write into authored domains, and each target reuses that domain's own insert or CAS path in the same transaction as an immutable receipt: new and existing personas, new characters (root, scenes and receipt together), existing characters (profile and scenes under one root revision, unreviewed graph kept, dependent scene removal refused), new lorebooks and existing lorebooks (reviewed entry ids reconciled, hidden policy fields kept). Receipts are per workflow, so later workflows can revise the same entity with fresh CAS tokens.

Lorebook generation stores immutable single-entry runs bound to one job and the conversation, lorebook, character or persona, model and prompt revisions it used. Staged lorebook projects keep their state on one project row changed by CAS, with frozen planner, writer, refinement and coherence runs stored as immutable documents: the planner attempt is persisted before the planning-to-outline CAS so a restart never redispatches it; outline approval, replacement, draft batches, per-plan success and failure, manual edits, approvals, refinement, coherence proposals and accepted changes are all project CAS operations with exact replay; parallel writer completions from one batch may each advance the project revision without invalidating each other, and a writer from an older batch is rejected; each coherence review cycle keeps its own request and job evidence; an explicit planner retry creates a new job and archives the previous attempt in the same transaction, keeping the old job; cancellation and its job events commit together (queued work settles at once, claimed work keeps its lease for cleanup or expiry recovery), and late writer results cannot change a terminal project; final apply reuses the lorebook aggregate writers and returns the same entry ids on retry, even after later edits to the book. Staged source documents are retained by project and source identity: admission writes their asset references with the project and requires ready assets, foreign keys protect those assets even when their retention class is temporary, and loading checks the references against the excerpt provenance in the run document.

## Jobs and usage

`JobStore` persists versioned job specifications, snapshots and an ordered event table. Each mutation loads the durable aggregates into the single lifecycle reducer from `lettuce-jobs`, applies it under `BEGIN IMMEDIATE` and writes only the changed jobs and events. Idempotency, leases, cancellation, retries, progress, pagination, recovery and retention behave the same across restarts and concurrent handles, with no second state machine. Pruning keeps terminal jobs that a speech transcription, synthesis or image generation still binds, and their ancestors.

The usage ledger (migration 10) is append-only. `usage_events` derive conversation ownership from the generation attempt (checked by trigger at insert, not by foreign key, so usage outlives a purged conversation) and store known counters or one explicit unavailable reason with immutable model and provider revisions. Optional counters (cached input, reasoning, cache write, web search) and the provider-reported cost are nullable, checked, non-negative values; raw counters are never clamped, and the cost is a finite REAL at full f64 precision. `job_inference_usage` admits each job-owned dispatch and settles its versioned result once. `usage_costs` and `job_usage_costs` keep immutable, versioned cost bases (prices, provenance, calculation inputs, optional OpenRouter evidence) separate from raw usage, and costs are recomputed with the basis version's calculator, never with current prices. All of it survives job retention cleanup.

## Speech, images and local models

- Transcriptions (14) and syntheses (18) are admitted against their job and settle once; a synthesis must name its exact output asset with matching provenance and retention. `SpeechCacheRepository` looks up reusable syntheses and treats a blob as cached only when no asset of it is referenced from any other foreign key column, discovered from the schema.
- ASR learning (16) keeps authored text apart from normalized lookup columns and never truncates it, reproduces scope and language filters and runtime order, stores ignored suggestions under a null-safe unique identity with a repeat count, and removes matching ignored rows when a correction is saved. A learning batch imports in one transaction with fresh ids and remapped links, or not at all. Voice examples reference audio assets with `RESTRICT`, and term and correction links use `SET NULL`.
- TTS (17) cross-checks provider kinds and versioned configs on every read; credential columns hold only scoped secret references and owner ids. Provider and voice updates use revision CAS and keep their creation time. Voices require a provider and go with it, and the deleted provider record is returned so secret cleanup can run separately. The discovered voice cache keeps the provider's response order and label map, is replaced in one transaction and is left intact on failure.
- Whisper manifests (15) are immutable and kept apart from user media; the model hub may delete the exact manifest after its bytes are gone, and retained legacy models are refused before that call.
- Image generations (22) bind one `image_generate` job; success can name only `generated_image` assets whose provenance names that job, and output links keep those assets alive. Terminal rows may be deleted from the playground history, pending rows may not.
- Local llama.cpp state (21): runtime reports per model file and generation metrics. Metrics have no automatic retention limit. Cursor reads clamp page sizes; an explicitly cleared row that belongs to a message's generation stays as `message_stats_only` (summary kept, samples dropped), and is found by `llm_generation_metric_for_message` through the message's candidate attempts. Triggers delete such rows when their candidate is deleted or message tombstoned. Neither table is backed up or synced.

## Sync

Migration 19 holds the sync journal: the local device identity, origin sequence and hybrid clock, the causal frontier, immutable change rows and frontier snapshots, peer frontiers, immutable incoming batches, conflicts, deferred changes, secret versions, conversation marks and fork notices, carried conflicts and deleted-entity stamps. The adapters in `sync/` implement the journal, the state scan (`SCANNED_CODECS`, in dependency order), incoming application and conflict resolution, and one snapshot codec per domain (conversations, memory under `conversation:<id>` or `pool:<character>` owners, companion state, plain rows, secrets). Persona and default-persona mutations also journal in the same transaction as their aggregate write. The lettuce-sync README describes the design.

## Backup and restore

Export (`backup_adapter`) reads everything a backup holds in one deferred transaction, through the same strict decoders the live adapters use: providers, models, prompts and selections, settings, audio providers and voices, personas, lorebooks, characters and groups with bindings (archived roots included), media metadata, ASR data, the full conversation graph in timeline order with turns, attempts, checkpoints, dispatches and tool state, jobs with inference evidence and costs, usage events and bases, operations and outbox events, companion state and effects, suffix rewinds, memory spaces with every embedding projection (stale rows and exact BLOB bytes included) and the dynamic-memory run graph. Scalar projections are checked, global limits apply while reading, and dangling references are rejected before encryption. Nothing is recalculated during export. Secret values and media bytes stay outside SQLite and are added by the app.

Restore admission (migration 20) records one immutable row per restore operation binding the source hash, plan fingerprint, staging receipt fingerprint and inventory counts; the same file can be admitted again under a new operation.

`restore_writer` fills an empty database in one transaction with deferred foreign keys, in dependency order:

1. Media blobs and assets, providers, models, prompts, audio providers and voices, personas, lorebooks, characters and groups with their bindings, exactly as exported (ids, revisions, timestamps, states), then settings, selections and ASR records. Blobs that were `missing` are inserted `ready` so their assets pass the ready-blob check, then marked `missing` again.
2. Protected snapshot and replay artifacts from their verified bytes.
3. Every conversation through the history writer in exact mode: exported operations and events, replay references, snapshot references for the launch and settings snapshots and for every turn's requested, resolved and speaker-decision models and each speaker dispatch's decision model, speaker, lorebook and memory attribution, failed or interrupted turns without candidates, shared pools, usage events and bases. Per attempt the writer restores its speaker dispatch while the turn is selecting a speaker, its initial dispatch with replay references and tool executions while the attempt runs (a tool walks from `requested` along the path its revision implies), and its checkpoints. Media refs that were historical at backup time are flipped back after insertion.
4. Work in progress at backup time is settled as interrupted through `lettuce_transfer::settle_in_flight_generation`: unfinished attempts get a derived interrupted usage event, unfinished turns become interrupted, turns without attempts are left out, running tools are interrupted and requested or validated ones cancelled.
5. Jobs and events through the job store's validation (in-flight jobs keep their state, so lease expiry recovers them as after a restart), job usage and bases; speech transcriptions and syntheses inserted pending and settled through their settle-once triggers.
6. Memory retrieval accesses, companion relationships, sessions, episodes and receipts, Soul states (replacing the rows character insertion seeded), scheduled notes, pool ownership, dynamic-memory approvals and runs. Each run source is inserted while its message briefly renders the source the run recorded; messages tombstoned at backup time are written hidden and tombstoned after the runs. Open background work stays open for its restored job. Companion turn effects go through draft, processing and children before settling; suffix rewinds and invalidations come last.
7. Legacy import evidence, restored run by run by walking its status guard, and imported legacy usage records.

Secrets, media bytes and the cutover to the new file belong to the app's restore coordinator. `carry_device_local_state_from` then attaches the previous file and copies what a backup never carries: Whisper manifests, the models folder (unless the new file names one), the LoRA library, generation metrics, the shell's install state and device settings (unless the new file has them), app usage days (keeping the larger active time per day), and the discovered voices and llama.cpp reports of providers and models that exist in the new file. A LoRA path in both files keeps the more recently updated row; a metrics row is skipped when the new file holds its id or the same generation under another id. The sync identity, journal, frontiers and conflicts stay behind, so a restored database joins sync as a new device.

## Legacy import

The legacy boundary reads the old app's `app.db` read-only and never modifies or deletes it.

Companion Soul growth comes from normalized `companion_soul_facts` rows ordered by creation time and fact id. When a character has no normalized facts, the reader keeps its `companion_shared_memory_state.soul_growth` column. A companion with normalized facts but no shared-memory row receives a default shared state containing those facts; malformed normalized evidence fails the read.

1. Preflight (`legacy_database_preflight`) opens the file read-only, checks it is one of `LEGACY_DATABASE_SCHEMA_VERSIONS` (92 to 96, which share the table layout the reader expects), and returns a bounded typed inventory.
2. Planning reads each domain completely, in stable order and without row-count limits, and fails on malformed data instead of dropping fields: personas, lorebooks with entries, ASR learning, providers and models (exposing only API-key presence and header names, types and lengths, so no secret value crosses the reader), characters, groups, sessions and the rest. `read_legacy_database_documents` reproduces the 22 documents the legacy backup exporter writes, with its exact column lists, ordering, defaults and JSON, so a live legacy database and a legacy backup archive feed one shared planner.
3. Admission seals a run in one immediate transaction: immutable source schema, inventory and plan fingerprints, stable destination id assignments (insertable only while admitting), secret owner ids and opaque references for pending keys and headers, and every skip. A run whose source fingerprint matches a run that has not failed replays that admission; a different plan for the same source conflicts; a partial unique index stops two live runs from admitting one source. A failed run can be retried under a new id.
4. Secrets and media: the read-only secret adapter loads one exact value on demand into `SecretValue`, and each secret or media object gets an immutable completion receipt (no value or digest for secrets; path, size, hash and destination asset for media, checked against a ready blob). The first media receipt moves the run to `importing`.
5. Materialization reuses the ordinary aggregate insert paths inside immediate transactions: personas and lorebooks once every media receipt exists, then providers, models and prompts (secret references rebuilt only from sealed assignments and completion rows), then the stages. Each stage writes one immutable `legacy_import_stage_results` row per `(run, stage)`, requires a `partial` run bound to a source fingerprint and its prerequisite receipts, rolls back entirely on a destination collision, and replays its receipt.

The stages are characters, groups, audio, settings, direct conversations, group conversations, usage records, creation helper, images and LLM metrics. Characters, groups, scenes, variants, starters, audio providers and voices take ids derived from their legacy ids and entity kinds through `LegacyIdScope`, so the same entity has the same destination identity across legacy sources and a replay derives the same ids; models, prompts, lorebooks and media are remapped through the sealed assignments. Conversation stages write every session through the history writer, restore memory, pools, companion state, Soul facts and scheduled notes, write per-message speed stats as `message_stats_only` metric rows, and fork unresolved legacy message conflicts into branches flagged in `sync_conversation_forks`. `complete_legacy_import_run` moves a `partial` run to `completed` only when every stage has a result row.

Legacy records that the old app itself ignored are skipped instead of aborting the import, and every skip is sealed with the run in `legacy_import_skips` and hashed into the plan fingerprint. Values it read leniently fall back to the value it used and are recorded as `legacy_value` skips keyed `<table>.<field>:<row id>`. Other malformed records abort. Legacy rows with no destination (`companion_turn_effects` beyond those tied to an imported turn, `sync_v2_conflicts`) are kept verbatim as `legacy_import_preserved_rows`, with BLOBs as `{"hex"}`, non-UTF-8 text as `{"text_hex"}` and non-finite REALs as `{"real"}`, and travel with the run in v2 backups.

## Hard delete

`purge_conversation` and `purge_character` delete an entity with every row that only it owns, in one immediate transaction:

- A conversation takes its participants, settings, branches, messages, revisions, candidates, turns, attempts, tools, checkpoints, dispatches, operations, outbox, snapshot and media references, sync marks and fork notices, its own memory space with items, projections, summary and runs, its companion session state, effects, receipts and continuity episode (a later episode is relinked to the deleted one's predecessor), and its growth, consolidation and lorebook entry runs. A shared pool stays, minus this conversation's runs, retrieval accesses and summary. Usage events and cost bases stay.
- A character takes its direct conversations, its pool, Soul, facts, receipts, relationships, sessions, episodes, scheduled notes, runs, scenes, starters, media links and lorebook bindings. Groups that list it keep their other members' order and mute state; the group revision moves while its update time stays, so two devices removing the same character reach identical content. A group left with fewer than two members or only muted ones stays valid and gets a `group_below_two_members` notice. Group conversations stay readable and keep running with the members left. Creation apply receipts keep the character id as a plain value, and replaying an apply whose character is gone answers `NotFound`.
- An entity with a live generation or a created or processing memory run attempt is refused as `Busy`. A companion effect still waiting for its memory cycle is queued work, not running work, and goes with the conversation.

`delete_lorebook` and `delete_prompt` hard delete a lorebook or prompt document with its entries in one immediate transaction after a revision check, and clean the live configuration that names it in the same transaction. A lorebook leaves every character, persona and group binding list (the rest are renumbered), every starter's explicit selection and every conversation's own selection, and it leaves the explicit lorebook selections recorded in a chat's launch snapshot (the chat's, its group's and its persona's, rewritten in `conversations.kind_json`); a conversation selection left empty selects no lorebook. A prompt is cleared from character defaults (direct, group and companion prompts), starters, groups and conversation overrides (which return to the launch default), and from the app default and feature prompt settings (which return to the built-in). Every owner that changed moves its revision, so a concurrent edit made with the earlier revision conflicts, and changed conversations reach the change feed. A protected or required built-in prompt is refused. History rows keep the id and name. Library media such as a lorebook icon stays.

Branches and messages restrict each other, so a purge runs with foreign key enforcement off and checks every foreign key into the touched tables before committing (`PurgeError::Integrity` rolls back). Enforcement is then restored and verified. Append-only tables keep their delete guards; each guard allows a delete only while the owner (conversation, character or memory space) is listed in `purge_authorizations`, which the purge fills and empties inside its own transaction. Launch snapshots and provider replays the deleted rows named go when nothing else references them, and every UUID in a deleted row's text that is a non-library asset id is queued in `media_gc_candidates`.

`collect_media_garbage` takes the queue. A candidate is kept and forgotten when anything still names it: a foreign key, a media assignment belonging to an admitting, admitted or importing run, or a partial run with an unfinished stage, a sync change still waiting to apply, conflict evidence, an unfinished job or its events, or the text of any other table except bookkeeping (media catalog, purge and sync journals, legacy import evidence, finished jobs, replay caches). Library media is always kept. Collection deletes the other assets and the blobs that have no remaining assets, then returns their objects for physical deletion after the commit. Completed import proofs keep immutable identities, content hashes, sizes and times after their catalog rows are removed. `media_object_retained` answers the orphan sweep for a blob in any state. `media_objects_in_file` reads a consistent snapshot and applies the same reference and Library retention rules as collection.

Deletes received through sync wait in `purge_queue` with the change that carried them; `run_queued_purges` decides each one again before purging. Entities kept and waiting to be sent back whole are in `purge_rejournals`. A busy entry stays queued without counting; one that fails eight times for another reason is dropped with a `dropped_after_failures` notice. `purge_notices` lists open notices and `dismiss_purge_notice` closes one. Usage cost target reads skip a job usage record they cannot decode and leave one open `usage_record_unreadable` notice for it.

`lookup_api_operation` reads a generic command/key receipt. `commit_api_operation` opens an immediate transaction, checks the request digest, runs the supplied mutation through `ApiOperationTransaction`, and stores its versioned result in the same commit. A matching retry returns that result without applying a mutation; a changed digest conflicts. Commands are unrestricted. Receipts outlive entity edits and deletion, travel in full backups and device-local carry, remain excluded from sync, and count as bookkeeping during media garbage collection.

Memory summaries identify their owning branch, and local run cursors and received cursors are queried per conversation and branch. Sync addresses each own space as `conversation:<id>:branch:<id>` while pool membership remains per conversation. Memory backup version 2 exports every own branch binding and restore writes those bindings after restoring the branch graph.

Fork labels and their edit timestamps live on `conversation_branches`. Every local and conflict fork stores the conversation title followed by ` (branch)` when it is created; historical writes preserve an explicit label or materialize that default. Sync can update the label while preserving parent, fork message and creation time. The label timestamp travels with history and stamps the branch payload independently of later head writes.

Branch overview reads hydrate labels and timeline counts in one read transaction. Globally unique branch ids resolve branch-only API commands to their conversation. Branch rename performs the conversation revision check, title or label update, operation receipt and outbox insert in one write transaction; an exact retry retains the original receipt and events.

Conversation lineage columns store source conversation and message ids without foreign keys. Aggregate and overview hydration, history inserts, sync roots and backup restore preserve them even when neither source row exists.

History of lorebook and prompt use keeps the source id and the name at the time of use without a foreign key: a turn's prompt (`conversation_turns.prompt_name`) and lorebooks (`turn_lorebooks.lorebook_name`), the lorebook entry, keyword, staged planner and writer runs, lorebook apply receipts, Soul writer runs and a derived prompt's source (`prompt_documents.derived_source_name`). A hard delete of the source leaves every such row; readers resolve a missing source as deleted and show the stored name. Restore and sync write these rows without requiring the source.

Conversation creation can stage its artifacts, aggregate, initial timeline, operation and outbox on an existing write transaction. The ordinary creator owns and commits that transaction; copy commands can share it with their API result receipt and additional profile, message and memory writes. A failure after creation staging rolls back the whole transaction, including the outer receipt.

`conversation_copy_adapter` writes selected content into an empty new root on an `ApiOperationTransaction`, retaining asset references and allocating fresh message/revision identities. The memory copy helper seeds from the source branch and remaps copied message attribution, preserving projections for identical text; a pooled target keeps its normal pool binding. Both helpers participate in the same transaction as creation and the API receipt.

Duplicate construction prepares the original launch snapshots with fresh participant identities and an empty initial timeline, then restores current participant overrides and added-member snapshots in the same transaction. Optional selected content and memory are written after the creator validates its authored launch, before the API receipt commits. Source snapshot assets are retained by references.

Branch deletion runs under the immediate mutation transaction. It retains parent and fork topology, preserves messages visible on descendant timelines, tombstones exclusive messages, releases their active media references and purges only the branch's own memory space. Created or processing memory attempts and nonterminal generation turns return Busy. Memory admission checks the branch lifecycle under the same transaction lock; completed retry histories are purged from leaves to parents with foreign keys enabled. Shared pool state and sibling spaces remain intact.

The copy transaction composes a prepared launch with an expected source conversation revision and optional source group or character revisions. The transaction rechecks those revisions, stages a new group through the ordinary validated group insert when needed, creates the conversation, writes selected content and memory, and commits its API receipt together. Variant-preserving copies use the history writer with fresh candidates, terminal turns and attempts, remapped selected edits, shared media assets and historical ownership for inactive variants. Provider replay and tool execution ownership stay with the original execution.

Copied scene messages retain an immutable reference to the protected source scene artifact in `conversation_message_scene_sources`. This provenance is separate from initial launch origins, so target scene defaults and launch-origin insertion rules remain intact. History backup and message sync include the reference; restoration and sync verify the artifact, attach it to the copied conversation, and preserve it after source purge.

Generic job-detail admission can return both the job snapshot and whether it was created, while committing the job, operation receipt and immutable input document together. Memory extraction uses this boundary to retain its frozen branch and source batch before a worker can claim the job.

Dynamic memory attempts retain their job claim generation alongside the job identity. Memory admissions, summary and round commits, capacity changes and owned effect settlements check that generation and the live job state within their write transaction. Soul-writer round commits receive the current claim generation and use the same guard. Exact settled replay returns stored evidence without applying a new write.

Memory item, own-summary and inherited-summary token counts allow null. The token-count port fills only unknown counts matching the source text; summary writes also match their branch and timestamp and commit together. These derived writes do not advance the space revision.

Manual memory edits execute inside the existing API operation transaction. Admission verifies the conversation and active branch, its resolved own space or pool, the conversation revision, source character/group and global settings revisions, and memory root revision before applying any write. Items or own summaries, optional embedding projections, uncapped branch edit history and the operation receipt commit together. Backup and sync carry history and undo state; sync rebinds device-local space and sequence identities.

Memory read scopes guard the conversation revision and active branch in one transaction and gather the selected space’s memory, summary, approvals and run outcomes. Fork seeding materialises the original inherited summary beside the own seed, so clearing a later override reveals the fork’s original summary. Shared-pool reads gather all bound conversations for job status.

Delete-after includes user edit histories anchored to removed messages in the existing durable suffix rewind. Tool outcomes and manual edits undo in reverse settlement order; memory, own summary, undo markers and rewind receipt commit together. Fork and selected-message copy seeding undo edits after their cut without changing the source space and replay retained edits that occurred after an in-flight run’s starting snapshot.

`dynamic_memory_cycle_reverts` records each reverted run once and `memory_error_dismissals` the failed job a space's status stopped showing. The revert runs inside the API operation transaction: it checks the revision, the run's state and its dependents, undoes the run's outcomes together with the user edits interleaved between them (the same event replay the delete-after rewind uses), restores the prior checkpointed or inherited summary only while the stored summary is still the run's own, clears the synced cursor of its branch and writes the record and the receipt. Rewinds, branch seeding, run cursors and the activity log all treat a reverted run as undone. Purges delete both tables with the space.

Memory job admission checks, inside its immediate transaction, that no other job of the conversation is still active under a different idempotency key; the second admitter gets `StoreError::AlreadyActive`, which the admission coordinator reports as a cycle already running. The same key still replays its job. A cycle revert also refuses when the manual edit history shows the user touched an item the cycle created or changed.

`memory_changes` is a journal with one row per conversation, moved to the newest position by triggers whenever a write could change what the memory view shows: items, summaries, space revisions, run and attempt state, memory job state, approvals, synced cursors, dismissals and reverts. A write to a shared space or pool marks every conversation bound to it, and a rolled-back transaction leaves no row. The commit hook that signals the conversation feed also covers this table; reading it needs no polling.

Cycle writes journal the exact item ids they changed in `dynamic_memory_changed_items`, in the same transaction as the item CAS. Revert checks this journal against later manual history, including supersession, decay and finish changes. Dynamic-memory backup version 6 carries the journal through restore.

Created staged lorebook projects live separately from planner runs, with document references that retain their source assets. Starting planning moves the project, frozen inference inputs and job together in one immediate transaction. API operation receipts share the transaction of library edits, prompt reset, default selection and staged project mutations; batch admission commits every writer with the project revision.

Library edits and staged project commands compose with the API operation transaction. A late receipt failure rolls back authored rows, source associations, job inputs and project transitions. Draft checkpoints verify the current claim attempt, lease and cancellation state in the same transaction, while exact checkpoint replay remains valid. Created projects retain their source assets before planning and require no model until a planner job is admitted.

Provider control transactions commit accounts, model cascades and operation receipts together. The reference-only provider_secret_gc journal records staged and retired native credentials for startup cleanup. One model-delete core clears character defaults, group overrides and app selections and promotes the oldest remaining default. Creation model references have no foreign key; their generated model_name columns read the frozen name from run JSON. Device settings carry a revision, and certificate writes use a single compare-and-swap.

Certificate sources are read under a 1 MiB PEM guard, including sources with inaccurate size metadata. The foundation migration retains the 128 MiB device-settings CHECK; migration checksums derive from the edited SQL.

Duplicate certificate imports return Conflict with CertificateAlreadyImported and the existing certificate id, separate from operation-id conflicts.

Device settings field updates read, modify and write under one immediate transaction. Models-folder relocation merges only folder and retained-root fields into the current record; embedding and dictation selections also use transactional field updates, preserving concurrent certificate changes.

Models-folder relocation reads retained roots inside its transaction and relocates only those current values. Unset roots remain unset, including roots cleared after the caller took its snapshot.

DeviceSettingsStore exposes transactional field updates and reads. Full replacement is confined to the database transaction helper explicitly named replace_device_settings_in, including backup restore and legacy import.

Model control writes use the API receipt transaction for CAS, default selection, duplication and shared deletion. Saving with no selected default selects the saved profile in that same transaction; duplication bypasses selection. A catalog snapshot reads profiles and the settings revision together. Foundation model-change triggers cover profile and account mutations and changed default selections; their commit signal wakes the existing coalesced API feed and rollback discards the signal. NanoGPT warning records retain the highest warned threshold per account and window in a separate immediate transaction, without storing secrets or imposing a count cap.

Model changes retain one increasing commit position. Quota warning records belong to provider accounts and cascade on deletion; late checks for removed accounts do not publish warnings.


Capability statuses are the only model scope source. Editor saves reject declared Unsupported modalities before writing. A reported metadata side marks listed modalities Supported and unlisted modalities Unknown unless explicitly Unsupported; an unreported side uses editor declarations.

A newly seeded app settings record stores a sampler layer with 2048 output tokens. Empty layers saved explicitly remain empty, and opening an existing database preserves its layer.

The settings API reads the global document, sampler layer and device document in one read transaction. Its writer validates selected references and commits the document, all four selection columns and the sampler layer under one revision CAS. Device embedding has a separate immediate transaction and CAS against the device record revision; stale edits conflict and a retry merges current certificate and folder fields. It never rewrites the synced global row. The fixed settings commands accept no operation key and create no job: an old revision conflicts on retry, and cancellation does not split a committed transaction.

Committed global, device and UI-state settings writes advance an in-process generation and notify settings listeners. Logging reads capture generation before reading their snapshot within one read transaction, so a sync winner that lowers the document revision still supersedes an older logging choice. Rollbacks notify nothing.

The settings commit feed watches app_settings, device_settings and device_ui_state. Profile-only writes stay on the model feed; selection changes still notify through app_settings. Device writes always use the device section, independent of transaction labels. Default-model foreign keys restrict direct deletion, so the shared delete transaction clears or promotes references before removing a profile.

The API metrics clear operation runs inside commit_api_operation, recording its count and request digest in the same transaction as clearing. A replay returns that count without clearing newer metrics, and a changed digest conflicts. Failed receipt insertion rolls back every metric change. Metric JSON decoding fails on malformed content instead of substituting empty values.

`usage_clear_before` runs inside an API operation transaction. A connection-local delete guard permits removal only during that command, while update guards and tombstone guards remain immutable. Candidate selection excludes unsettled dispatches and live generation or job owners. Costs, usage rows, exact ownership tombstones and the operation receipt commit together; rollback and process interruption preserve the original ledger. Synchronization consumes tombstoned ids before resolving references; a synced legacy record is matched to its tombstone through the same `UsageTombstone` key the clear wrote, decoded from its `run_id:source_id` sync id.

Media GC and kept-database media discovery share the same reference and Library-retention rule. Kept discovery runs in one read transaction and returns only content hashes retained by that rule, rather than every cataloged blob.

A write refused because a cutover fenced the file (SQLite `READONLY` under `query_only`) is `DatabaseError::WriteFenced`, never a generic SQL error. A file-backed database holds a shared operating-system lease for the lifetime of its connection. The lease, the deletion reservation and the cutover write fence lock a sidecar file next to the database (`<name>.use.lock`, `<name>.writes.lock`), never the database file itself: on Windows a whole-file lock on the database would block SQLite's own writes, and on Unix closing an extra handle on the database would drop SQLite's POSIX locks. The app can reserve an unused file for deletion with a nonblocking exclusive lease; a symlink or nonregular file is refused. SQLite closes before the shared lease is released. In-memory databases have no file lease.

Media import completion inserts normally require a ready asset and blob matching the sealed assignment. Verified backup restore holds a private connection permission only while inserting import evidence; the guard still requires the assignment, hash and size to match and checks any surviving catalog identities. The permission is revoked on success, failure and unwinding, and the surrounding transaction commits or rolls back all evidence together.

Media library pages read image and audio assets of every retention class in one transaction, ordered by update time descending and identity ascending. Their cursors bind the media kind and clamp only page sizes. One reference probe builder supplies GC, kept-set capture, library references and removal. Unknown reference domains or missing assets fail typed.

A media removal holds an immediate transaction from reference checks through catalog deletion and its API receipt. Referenced assets return their owning domains and identities without changing retention. An unreferenced Library asset becomes collectable and leaves the catalog in that same transaction; an exact receipt replay returns the committed release list, while a changed digest conflicts.

Persistent connection guards hold a shared operating-system write gate through each database operation. A cutover takes that gate exclusively, records a durable read-only marker and captures its retained media before switching the pointer. Existing connections apply SQLite query-only mode when they next enter the database; opening another writable handle to a marked file fails with WriteFenced. Recovery clears the marker only for the file selected by the active pointer. The gate also covers job admission, claiming and settlement.

The file write fence is readable independently of a SQL connection so hosts can leave queued work untouched after cutover. Each connection operation still takes the shared cross-process write gate and applies query-only mode, closing races between the host check and the SQL write.

The usage report adapter reads terminal events, dispatches, their immutable cost bases, imported usage rows and cleared identities in one read transaction. It resolves imported owner identities with the recorded source scope and uses frozen display metadata rather than current catalog names. The usage domain selects charges and computes pages, statistics and CSV from that same snapshot without a record count cap.

Storage optimization holds the connection mutex before acquiring the exclusive database-file write lease. It refuses a kept file, checks the TRUNCATE checkpoint result and runs VACUUM while other handles wait for the write lease. Cancellation uses the SQLite progress callback and removes that callback before releasing the connection. No usage deletion permission or schema constraint changes during optimization.

Cost-target reads select missing settled dispatch costs consistently with their owner state, immutable provider attribution and operation receipts. Exact ownership tombstones distinguish explicit clearing from missing or corrupt evidence; no pricing write or report query restores a cleared dispatch.

Storage inspection opens an existing database in SQLite read-only mode and reads ready blob identities, kinds and recorded sizes or its device-local model folder settings. It does not run initialization or migrations and cannot create a missing database file. The application combines these snapshots under its database-file lifecycle lock.

A fenced database connection can close its native SQLite handle and file-use lease while its Rust owner remains alive. Later reads and writes return a closed-connection error. Closure is idempotent, refuses an unfenced database, and restores the original connection if SQLite cannot close it. This permits a reset coordinator to rename the kept file after every owned handle releases it, without rebinding an existing backend.

Reset reads its seed only from a write-fenced source. Fresh-file creation refuses an existing target and inserts provider accounts and device-local model folders in one transaction. Explicit job identity admission keeps the reset command and its replay receipt atomic in the new database. Opening a fenced filename fails before creating a database file, and reset closes native handles before the host renames the source.

Library media association deletion and replacement queue the prior asset for collection inside the owning transaction. This covers character and persona media, scene assets, presentation references and group backgrounds, including writes made by synchronization. Collection rechecks retained references and Library retention before removing anything.

Character duplication writes the copied authored graph, lorebook bindings and scheduled notes together. Notes receive fresh identities and retain their schedule; the companion Soul starts from the copied authored configuration. The resulting reference report includes bound lorebooks even when archived.

Library changes use the SQLite pre-update hook to collect parent identities and publish deduplicated changes from the existing commit hook. Full rollback discards pending changes. A savepoint rollback inside a transaction that commits, or a disk commit failure, may cause an extra harmless refresh. Default persona changes refresh both selections. Listeners run on the committing thread and must not access the database.

Group hard deletion purges every conversation launched from that group in the same immediate transaction as its catalog graph and API replay receipt. Busy conversations prevent the whole purge. Persona hard deletion clears the default selection, makes explicitly selected groups inherit, clears explicit conversation overrides, nulls nullable helper run references and removes media and bindings; immutable helper receipts retain historical persona identities without a live foreign key. Both entities participate in the existing queued sync-delete and unseen-change protection.

Lorebook, prompt and sync conflict tables use the same commit hook as the library feeds. Companion changes refresh the owning character. No statement callbacks or savepoint snapshots are kept.

Character, persona and group lorebook binding commands compose the existing typed binding mutation in the API receipt transaction. The relationship list and owner revision change together; an aborted receipt insertion rolls both back.

The authored character duplicate can run on an existing API operation transaction, sharing its atomic commit with replay evidence. The ordinary typed repository operation uses the same copy function and owns its transaction.

Persona editor saves reuse the persona revision, media replacement and canonical change journal operations inside the API receipt transaction. Creation assigns repository identity and revision metadata; edits compare the root revision before replacing authored fields and media.

Character editor saves share the graph replacement writer with sync while keeping local reference validation and companion Soul reconciliation. The API transaction checks the root revision before replacing fields, scenes, variants, starters, media and presentation references, then commits replay evidence with the graph. Existing child timestamps and revisions survive unchanged content; changed children advance their revisions, and new children receive server metadata.

Group editor saves use the existing group graph and scene metadata writers inside the API receipt transaction. Creation captures the default persona under the same transaction, storing an explicit selection or disabled selection when no default exists. Unchanged membership remains editable after member deletion; explicit membership edits retain the typed membership and reference checks. Local saves reject missing model overrides instead of applying sync cleanup.

Character lifecycle changes share one transaction writer between the typed repository and API receipts, preserving authored children while advancing the root revision.

Character API purges check the root revision and receipt in the purge transaction, and refuse active group turns whose selected speaker is the character or whose unresolved selection still includes it. Other members can finish their turns. Group search uses the latest conversation update time as its activity key, with the group update time used only when no conversation exists. Library upload installation reuses the blob registration and asset creation writers in the owner transaction, including content deduplication and restoration of missing blobs.

Library deletion uses one kind-parameterized purge operation and revision check. Character, persona and group pages share their adapter search path; the existing key/identity cursor also binds entity, sort, normalized query and filter flags. Saves compare media links and presentation references, preserve surviving scene rows and update changed asset links without queuing retained assets for GC. Persona purge changes dependent revisions and selections while preserving their timestamps.

Character and persona media saves share a diff writer that retains unchanged links. Character scene assets are compared across the whole character before per-scene inserts, so link identities can move between scenes. Group scene assets remain scoped to the single starting scene and require image assets.

Legacy entity identities derive from the entity kind and legacy identity in one source-independent namespace. Different restore sources map the same entity to the same destination identity; every restore still writes a fresh database. Secret-store references remain unique to an attempt so kept databases retain their credentials.

Legacy preflight checks an available settings schema version before requiring modern root tables. An older database can therefore report its upgrade requirement without satisfying the modern schema; accepted versions still require every root table.

The backup index stores one device-local record per destination URI, ordered by creation time. It is copied with device-local state during restore and excluded from backup documents and media-reference probes. Index removal and its API replay receipt share a transaction.

Backup export and restore checkpoints validate that the job remains Running and that its claim still belongs to the caller, then update the stage and existing job detail in one transaction. Accepted cancellation prevents an irreversible checkpoint, and a failed detail write rolls back the stage change.

Lorebook and prompt feeds watch their root and entry tables and publish once per committing transaction. The sync conflict feed watches canonical conflicts, conversation fork notices and preserved legacy rows. Companion Soul facts and their links, scheduled notes, shared relationships, session state and continuity changes refresh the owning character through the library feed. Context retirement detaches these listeners with the other database feeds.

Sync conflict resolution reuses the canonical codecs for full character, lorebook and prompt snapshots inside the receipt transaction. The database serializes resolution and incoming apply, verifies the observed current change and materialized snapshot, and commits the entity, resolution journal entry, conflict status and API replay receipt together. Conversation fork acknowledgment uses the same receipt boundary.

The legacy conflict reader maps supported preserved snapshots to their imported identities and returns differing current, local and incoming fields. Fields with no current authority have an explicit NotMapped value. Rows without either snapshot remain provenance. Dismissal sets dismissed_at once without modifying the preserved row JSON or the entity; the foundation trigger rejects every other update and deletion. Backup carries the marker with the evidence.

Legacy conflict fields use NotMapped for every current value when the entity is missing; actual null fields on existing entities remain JSON null.

Entity file imports reuse ApiOperationTransaction. Character and persona aggregate writers share their existing implementation with the scoped import methods; starter append keeps lifecycle and revision checks. Group chat import inserts the prepared group and historical transcript in one transaction. The chat job's successful transition and application receipt join that scope, while admission stores its request in the existing job detail. Media catalog installation reuses install_library_upload; an import rollback removes those rows with the aggregate. No import staging table or export receipt is required.

UEC 3 imports reuse the scoped lorebook, prompt, persona and starter writers inside the entity operation receipt transaction. Persona plans preserve disabled lorebook bindings through the existing binding mutation path. Portable LoRA hints reuse image_loras discovery and an exact unique filename query; no transfer-specific storage is added.

UEC 3 resolves portable LoRA file hints through an unfiltered SHA-256 file lookup and a unique exact filename lookup on the existing library repository. The metadata cache lookup keeps its discovery-data filter, so recording a new file cannot hide cached metadata for identical content.

Library character description/definition and media source-label searches filter before applying the keyset page limit. Query text and search mode are part of cursor scope; neither path materializes the full library for UI search.

The library_counts read model returns active character/persona/lorebook counts and all image/audio asset counts in one SQLite statement. It does not load records or media references.

media_library_search can omit usage discovery for metadata-only pages. The existing media_references reader supplies usage on demand; media_library_page keeps its full-reference behavior. Omitting usage bypasses reference-probe construction and per-asset cross-table scans without changing catalog ordering or cursor scope.
