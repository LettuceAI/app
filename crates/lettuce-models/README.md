# lettuce-models

Provider accounts, model profiles, per-model settings, and the pure resolvers that merge layered settings into the exact parameters for a request.

This crate does no I/O. Persistence is behind synchronous repository traits implemented in `lettuce-database`, and accounts only hold `SecretRef`s from `lettuce-settings`.

A `ProviderAccount` describes one connection (`provider_kind`, `ProviderProtocol`, endpoint, TLS/streaming flags, optional `api_key_ref`, `SecretHeader`s, and a `ProviderConfig` variant for standard, custom, ComfyUI, or Ollama with an optional Sprout hardware probe).

A `ModelProfile` always belongs to one explicit account with no fallback. It holds `external_model_id` (for local runtimes, the model file path or `UNPICKED_LOCAL_MODEL_FILE` when synced from another device), display name, `ModelKind`, three-valued `ModelCapabilities` (`Supported`, `Unsupported`, `Unknown`), chat parameters, per-feature parameter slots, and `LlamaCppSettings` / `StableDiffusionSettings`.

`resolve_chat_profile` (`resolution.rs`) checks `ExpectedModelIdentity` so a request can't run against a model edited underneath it, requires needed capabilities to be `Supported` (rejecting `Unknown`), resolves parameters in operation -> session -> model -> app order, computes reasoning budgets, and freezes the model display name and provider label for history and usage.

`resolve_llama_settings` (`llama_resolution.rs`) resolves llama.cpp settings in session/feature -> model -> app order, handles K/V cache pairs and multi-GPU pins, and applies the fixed `LlamaMemorySampler` override for dynamic memory calls. `model_paths.rs` rewrites local model, projector, draft, diffusion component, and base LoRA paths atomically when moving the models folder.
