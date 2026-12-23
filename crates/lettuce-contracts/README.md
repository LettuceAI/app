# lettuce-contracts

Transport DTOs for the IPC boundary between `lettuce-app` and the frontend (`apps/tauri` and `apps/ui`).

This crate depends only on `lettuce-types` and `serde`, has no logic of its own, and is never imported by domain crates. Keeping IPC shapes separate lets domain types evolve without silently breaking the frontend. When `apps/tauri` enables the `specta` feature, these types export TypeScript bindings to `apps/ui/src/api/generated/bindings.ts`.

IDs cross as UUID strings and timestamps as Unix epoch milliseconds. Media never crosses IPC as raw bytes or base64: views carry `AssetRef` (ID, `lettuce-asset://` URL, optional `preview_url`), uploads pass a `FileSource` path or Android `content://` URI, and exports pass a `FileTarget`.

Every command returns `ApiError` on failure with a stable `ApiErrorCode`, optional typed `ApiErrorDetails` (invalid field, missing model, HF/Ollama/quota failure, etc.), and an English log message. The frontend localizes from code and details. Mutations carry a `client_operation_id` for idempotency and an `expected_revision` for optimistic concurrency.

The DTOs cover provider/model catalogs and verification (`lib.rs`), conversations and streaming turns (`conversations.rs`), local models/HF/Ollama (`local_models.rs`, `hugging_face.rs`, `ollama.rs`), Smart Creator (`creator.rs`), scheduled notes (`character_notes.rs`, `group_notes.rs`), library editors, memory, companion state, settings, media library, usage, logs, backups, entity file transfers, and sync.
