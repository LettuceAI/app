# lettuce-app

The composition root and application layer. Every workflow that crosses domain boundaries lives here: chat launches and turns, background memory/companion/lorebook jobs, image and speech execution, model installs, file import/export, backups, legacy migration, device sync, and hard delete.

This crate can depend on every other workspace crate, and only `apps/tauri` depends on it. It has no Tauri dependency: `api/` exposes plain async functions over `lettuce-contracts` DTOs so the whole backend can be tested without a webview.

## Layout

- `composition.rs`: `AppBackend` startup, shutdown, database cutover, and coordinator constructors.
- `api/`: host-facing async commands (`ApiContext`, `ApiError` mapping, `ApiEventSink`), generation worker, generic job runner, and change feeds.
- `launch/`, `conversation/`, `generation/`: launch planning, settings and participant updates, context assembly, provider runtime wiring, built-in prompt catalog, turn execution, reply helper, and scene-image follow-ups.
- `companion/`, `memory/`: companion turns/clock/Soul jobs, Thymos and Eidos installs, dynamic-memory cycles, retrieval, and delete-after rewinds.
- `lorebook/`, `creation/`: entry/keyword generation, staged lorebook pipeline, and Smart Creator agent loop.
- `image/`, `speech/`, `models/`: remote and local diffusion, Whisper/TTS/Kokoro coordinators, HF/CivitAI browsers, GGUF/runtime installs, llama.cpp host, and models-folder moves.
- `files/`, `backup/`, `legacy/`, `sync/`, `usage/`, `deletion/`, `jobs/`: entity file transfer, encrypted backup export/restore, legacy migration, sync transport/coordinators, OpenRouter cost capture, purge/GC, and startup recovery.

## Runtime notes

All `lettuce-database` calls are synchronous SQLite transactions dispatched via `ApiContext::blocking` (`spawn_blocking`), never on async executor or UI threads.

Background execution is event-driven rather than polled. `ConversationGenerationWorker` runs queued chat turns one at a time and streams deltas directly to the turn's `GenerationEventSink`. `JobRunner` runs all other job kinds across per-kind concurrency lanes. `JobFeed` and `ConversationFeed` listen to SQLite commit hooks (`on_job_change`, `on_conversation_change`) and coalesce bursts (250 ms) into `ApiEvent`s.

Embedding (v4/Eidos) and emotion (Thymos) models load lazily on first use and never block startup; chats report missing required models before sending. Local `llama.cpp` and `stable-diffusion.cpp` are mutually exclusive so they never compete for VRAM. `apps/tauri` supplies the native `SecretStore`, `FileAccess`, asset URL base, event broadcast sink, and calls `startup()` / `begin_shutdown()`.
