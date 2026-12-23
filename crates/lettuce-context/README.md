# lettuce-context

Prompt documents, lorebooks, lorebook bindings, and the pure rendering and keyword-matching engines that operate on them.

This crate is pure (no SQLite, settings, or model calls). Conversation assembly lives in `lettuce-app`, persistence in `lettuce-database`, import/export in `lettuce-transfer`, and sync in `lettuce-sync`.

## Prompts

A `PromptDocument` is an ordered list of `PromptEntry`s with a `purpose` (chat templates, background jobs, or `RuntimeText`), `provenance`, and `behavior_version` (`LegacyV1` or `DeterministicV2`). Entries can carry `PromptEntryCondition` trees (capped at depth 16 / 256 nodes), optional image-slot payloads, and injection positions (`Relative`, `InChat`, `Conditional`, `Interval`).

`render_prompt` and `render_prompt_snapshot` validate placeholders for the document's purpose, evaluate conditions, resolve non-nesting `{{#if}}...{{else}}...{{/if}}` blocks, and substitute placeholders in a single pass so substituted text is never re-scanned. In direct and companion chats, `Relative` entries referencing per-turn values (lorebooks, memory, companion state, dates) are moved into chat at depth 0. `explain_prompt` and `preview_prompt` return selection reasons and substitution spans for the editor.

Built-in prompts are seeded from `lettuce-app`'s JSON catalog via `PromptBootstrapPort` with stable entry keys and content digests, so unedited built-ins refresh on app updates while user edits stay intact.

## Lorebooks and bindings

`LorebookMatcher` evaluates entries against either the last `scan_depth` messages (`RecentMessageWindow`) or only the latest user message (`LatestUserMessage`). Literal keywords support whole words, multi-word substrings, prefix `*`, `(a|b)` phrase patterns, no-space scripts (CJK/Thai/etc.), and Turkish/Azerbaijani `I/İ/ı` folding; regex keywords compile with `regex` limits. Secondary keywords support `and_any`, `and_all`, `not_any`, and `not_all`.

`resolve_lorebook_activation` and `resolve_lorebook_snapshot_activation` deduplicate books across sources (character, persona, group, starter, conversation), order active entries globally, and enforce the 4 MiB active-content limit. Character, persona, and group bindings use the owner's revision as CAS token. `count_tokens_batch` counts tokens with `tiktoken-rs` (`o200k`) for editor previews.
