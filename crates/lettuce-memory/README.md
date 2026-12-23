# lettuce-memory

Domain model for long-term conversation memory: branch-owned spaces, items, cumulative summaries, the dynamic-memory tool contract and reducer, duplicate consolidation, manual edit history, and suffix rewinds.

This crate is pure. `lettuce-database` implements the repository traits in `port.rs`, `lettuce-app` runs memory cycles and retrieval, and `lettuce-embeddings` owns rebuildable vector projections.

## Spaces, items, and summaries

Each branch (and each group member's perspective) owns its own `MemorySpaceSnapshot` guarded by a `Revision` CAS. Spaces are never shared across conversations.

A `MemoryItem` holds a UUID `id`, a unique 6-digit `short_id` (what the model references), `origin` (user/model/import), nullable `MemoryCategory` (6 roleplay + 6 companion categories), hot/cold and `is_pinned` flags (pinned cannot be cold), basis-point `Score`s (0..=10000), retrieval counters, optional source-message/time attribution (`turn` vs `user` precision), and supersession links (`supersedes`, `superseded_by`).

`MemorySummary` holds the cumulative summary, nullable token count, and (for model/import summaries) a half-open message window that advances the branch's `summary_cursor`. User-authored summaries have no source window and don't move the cursor. `MemoryRetrievalRepository::apply_retrieval_access` updates access counts and cold-to-hot promotion per row without bumping the space revision, so chat turns and background memory cycles don't collide.

## Dynamic memory cycles and rewinds

In a background cycle (`Auto`, `AskFirst`, or `Manual`), `DynamicMemoryRun` freezes the branch slice, messages, model profile, and tool contract, committing `start_cycle` importance decay atomically so retries never decay twice. The cycle commits one cumulative summary checkpoint, runs up to 100 tool rounds (`create_memory`, `delete_memory`, `pin_memory`, `unpin_memory`, `done`, plus JSON/XML fallback), repairs untagged creates via `retag_memory`, optionally runs bounded duplicate consolidation (one-to-many supersession), and trims/demotes via `finish_cycle`.

Semantic duplicate evidence is gated by Levenshtein similarity <= 0.59 so edited facts aren't dropped as paraphrases. User manual edits (`MemoryManualHistory`) are uncapped and protected from in-flight cycles via `skip_user_edited_calls`. `MemoryCycleRevert` undoes a finished cycle (unless blocked by a dependent later cycle or later manual edit), and `DynamicMemorySuffixRewindRepository` unwinds runs built on deleted messages in reverse order and restores the prior summary.
