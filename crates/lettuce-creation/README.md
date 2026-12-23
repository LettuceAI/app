# lettuce-creation

Pure domain models, tool contracts, reducers, and durable run records for AI-assisted authoring:

- Creation Helper (`model.rs`, `tool.rs`, `attempt.rs`): conversational agent that drafts or edits a character, persona, or lorebook through tool calls.
- Lorebook entry & keyword generators (`lorebook_entry.rs`, `lorebook_keyword.rs`): single entry or keyword proposals generated from a conversation.
- Staged Lorebook Generator (`staged_lorebook.rs`): multi-stage pipeline (sources -> outline -> batch drafts -> review/refine -> coherence -> commit) for building a lorebook from documents.

No model-facing prompt text lives here; tool descriptions and fallback prompts come from `lettuce-app`'s built-in prompt catalog. `lettuce-app` runs the jobs and provider calls, and `lettuce-database` implements the repositories.

In the Creation Helper, each user turn produces an immutable `CreationProposal` holding the updated `CreationDraft` and per-call outcomes, checkpointing up to 8 inference rounds (with JSON/XML fallback when native tools aren't used). Tool arguments are parsed leniently so one bad call becomes a `Rejected` outcome without failing the batch. Regenerating the latest turn rewinds the workflow to that turn's base proposal while keeping history. Applying a confirmed proposal goes through the target domain's normal CAS invariants atomically with an immutable receipt, then closes the workflow permanently.

The staged lorebook generator extracts bounded excerpts (20,000 chars each, up to 50 MiB/source and 200 MiB total) from text, Markdown, or PDFs (`pdf-extract`), plans an outline (5-50 entries), drafts entries concurrently in batches of 3, supports manual edits, refinement, and coherence proposals, and commits non-blank drafts with stable plan IDs and an idempotent receipt.
