# lettuce-companions: legacy parity notes

Facts about how `lettuce-companions` relates to the legacy app (2.2.x). The crate README describes the current design; this file keeps the comparison.

## Legacy parity

- The verified companion growth, consolidation and Soul-writer behavior is pinned in `fixtures/legacy-import/companion-tool-scenarios-v1.json`.
- The Soul policy carries forward legacy's category mutability table, the exact 0.55/0.70/0.85/1.0 confidence thresholds, confidence and weight clamping, the validity rule, semantic-slot supersession, locked protection, the twelve-active-fact consolidation threshold and the forty-item superseded-history bound.
- Legacy's sixteen-item limit is kept as the growth coordinator's fresh-memory input limit and is not applied to the number of proposed facts.
- Growth exposes legacy's required `record_growth` contract, reduces the first matching native call or legacy's structured-text fallback, keeps legacy's fallback of source indices to all supplied memory ids, and copies legacy's category order, effective facts and first sixteen non-blank memories with zero-based numbering.
- Consolidation keeps legacy's input exactly: the readiness check, the authored/core/growth prompt facts, the required `consolidate_soul` schema, first matching native call, structured-text fallback, core adjustment filtering and retirement ids.
- The Soul writer keeps legacy's contract without the baseline-affect tool, with four choices as regulation style, and legacy's working-draft reducer: zero defaults, clamps, provider order, first `done` wins, the 0.7 authored-fact confidence gate, weight default and clamp, generated identity and timestamps, forced historical locking. The prompt values keep legacy's blank-input fallbacks, pretty current-Soul JSON and final instruction. The structured fallback accepts legacy's JSON aliases and `soul_ops`/`operations` XML roots.
- Scheduled notes copy legacy's fields and recurrence semantics, the `available_at` then id order, the 1000-character per-note truncation and 4000-character block cap.
- Durable Soul state belongs to the chat: a 1:1 chat grows its own Soul and starts from the authored settings. Legacy shared growth across the character's sessions; on import each legacy chat takes a copy of that shared growth along. Group chats still use the character-level Soul.
- The authored config keeps all twelve legacy identity categories and typed authored facts; initial durable state follows legacy's `normalize_for_storage` order; the serialized config keeps legacy's camel-case field names, including the nested `prompting.promptTemplateId` and `prompting.styleNotes`.
- The emotion and relationship math is deliberately not legacy's (see [docs/emotion-engine.md](docs/emotion-engine.md)): six feelings that move per message replace legacy's ten emotions with felt, expressed and blocked values, baseline affect and time-based decay; four settings replace the nine regulation sliders. Kept from legacy are the bipolar damage and recovery constants of closeness, trust and affection. Legacy feelings are not carried over and start at rest; the relationship is kept.
- `CompanionStateRepository` separates ownership as legacy did: emotional state per conversation, relationship per character plus persona, independent of memory sharing.
- The classifier reading is deliberately not legacy's: a label counts when it reaches its threshold in a text window, 22 of the 28 GoEmotions labels move a feeling, and without a model nothing moves.
- The prompt state keeps legacy's relationship bands (release 2.2.5: seven steps for closeness, trust and affection with the -0.15 and -0.25 neutral floors, five tension steps), and names feelings by strength (slight, clear, strong) instead of legacy's top dimensions.
- Legacy's `timeAwareness` or `context.timeAwareness` is the character's `time_awareness` default in `lettuce-characters`, the default for new conversations like legacy's seeded session preference; a stored soul that still carries `timeAwareness` lifts into it when the defaults decode.
- Legacy's `memory.sharedAcrossSessions` (default on) has no field in the model any more; the legacy import reads it only to decide whether an imported chat takes over the pool's memories. A companion-mode character whose legacy config is missing or unreadable imports it off, as legacy read it; a null or mistyped `memory` or `sharedAcrossSessions` also imports off, as legacy's failed parse did. Legacy companion sessions keep their own memories beside the copy of the shared ones. Memory follows the memory toggle (see the `lettuce-database` README).
- Continuations keep legacy's zero-delta seed with no user-message owner; effect settlement copies legacy's summary formula.
- User edits are legacy's `companion_clear_soul_growth` (every entry, authored and locked included), `companion_remove_soul_growth` and `companion_set_soul_growth_lock`. An edit that changes nothing writes nothing, where legacy answered without a write. User edits never prune superseded history; legacy's edits did not bound it either.

## Deliberate differences from legacy

- Processing effect batches identify each source turn's branch, so sibling branches in one conversation do not share a batch. Legacy queued effects by session id (`old-code/src-tauri/src/chat_manager/memory/flow.rs:1722-1732`), because each branch was a separate session.

- A growth or consolidation change set is atomic at one expected revision.
- The emotion classifier thresholds come from the classifier (Thymos's calibrated per-class thresholds) instead of legacy's SamLowe thresholds (`neutral` 0.55; love, caring, gratitude, remorse, anger, sadness and fear 0.18; others 0.22). This was a user-approved change.
- `companion_remove_soul_growth` removes an entry by its stable id instead of its list position.
- `share_soul_growth_across_chats` and `share_memory_across_chats` are removed (decided by the user on 2026-12-14: relationship, emotions, Soul growth and memories stick to the chat, in 1:1 and group chats). Values stored by older versions are read once by migrations 0065 and 0068 and by the restore of an older backup, then ignored.
- The other legacy `memory` config keys were never read and are recorded as dropped.
- Story times before 1970 are kept as negative epoch milliseconds: scheduled-note start and end times, the instant a note is checked against, recurrence occurrences, Soul fact times, and growth and consolidation run times stamped from the companion clock. Legacy stored these as u64 and clamped earlier times to 1970 (`old-code/src-tauri/src/storage_manager/companion_scheduled_notes.rs:249`). Real-clock bookkeeping (note created and updated times, Soul writer times) stays non-negative. The exact instant 1970-01-01T00:00:00.000Z still acts as the "unset" sentinel for runtime state times (`state.rs:685-704`) and authored fact times (`soul.rs:312-317`).
- Daily and weekly notes take the most recent occurrence at or before now: when the occurrence on now's date (or week) is later than now, the previous one is used. Legacy returned that later occurrence (`old-code/src-tauri/src/storage_manager/companion_scheduled_notes.rs:170-184`), so a note with a recurrence window counted as active before its window opened.
- Monthly recurrence computes the candidate in the current month. Legacy added the month difference to the start month without carrying into the year (`old-code/src-tauri/src/storage_manager/companion_scheduled_notes.rs:188-194`), so a monthly note failed whenever its start month plus the elapsed months passed December (a November note checked in February).

## Known gaps

- A growth run admitted before a sharing-toggle flip still applies to the owner it started with.
- Sync treats an authored-only, unsuperseded Soul (including an empty one, which is what a companion without authored facts starts from on every device) as an untouched seed that loses to a concurrent learned change. A clear, or an edit that leaves only authored facts, made while another device grows the Soul concurrently, is overridden by that growth. Telling them apart needs a synced "edited by the user" marker in the Soul payload.
- The usage ledger does not cover provider-internal retries or automatic pricing capture.

## History

- The Soul-writer fault injection tests verify no extra provider call or false checkpoint on admission and settlement faults; a successful later retry keeps the pending usage record separate from completed dispatches.
- SQLite app scenarios verify persisted usage details in all three workflows. Missing checkpoint usage in older saved runs defaults to none.
- Verified ONNX tokenization and model execution for the classifier moved to `lettuce-embeddings`; model discovery, prompt rendering and direct companion turn wiring are done. The previous README listed provider and job coordination and frontend events for the classifier, and worker execution for turn effects, as deferred application work.
- Soul growth user edits were added on 2026-09-23.
- The previous README said "Foundation scaffolding is active"; the crate has since filled in the domain described in the README.

Legacy rejected a scheduled note for a non-companion character with its own error text (`old-code/src-tauri/src/storage_manager/companion_scheduled_notes.rs:263-281,391-458`). The rewrite intentionally accepts notes for every character, and the only character error left is `CharacterNotFound`.

Authored facts a Soul-writer round proposes get ids derived from their content and the round time. Random ids made the stored run fail its own replay check, so any round that set authored facts could not be saved.
