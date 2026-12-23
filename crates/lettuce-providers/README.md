# lettuce-providers

Adapters for chat inference, remote image generation, model discovery, key verification, Ollama model management, and OpenRouter billing lookups.

Wire DTOs stay private. Callers pass provider-neutral `InferenceRequest`s (from `lettuce-conversations`) or image requests (from `lettuce-image-generation`) and get back normalized outcomes. Secrets are read per request from `lettuce_settings::SecretStore`, HTTP goes through `lettuce-network`, and stream emission/cancellation goes through `lettuce-inference`.

## Chat providers

Each wire protocol is a family with its own trait (`OpenAiWireProvider`, `AnthropicWireProvider`, `GeminiWireProvider`, plus `ollama.rs` and desktop-only `llama_cpp.rs`). Individual provider files (`providers/<kind>.rs`) only override what differs from the family default: paths, headers, reasoning wire policy, tool-choice mapping, and static `DESCRIPTOR` metadata. Unknown provider kinds are rejected instead of falling back to OpenAI.

`streaming/` frames SSE and NDJSON across arbitrary byte boundaries with no per-record size cap (needed for streamed base64 images). Mid-stream cancellation returns any text, reasoning, and images received so far.

Extended thinking with tools (Anthropic thinking blocks, Gemini `thoughtSignature` parts) stores exact native assistant blocks via `ProviderReplayArtifactPort` and sends them back verbatim on continuation. Usage counters are reported in each provider's own terms without inventing zeros or converting between billing semantics.

## Other operations

`list_models` and `verify_api_key` handle catalog discovery and credential checks (with credential redaction on error text). `ollama_hub.rs` handles Ollama inventory, pull, and delete. `openrouter_pricing.rs` fetches OpenRouter endpoint pricing and generation billing metadata into `lettuce-usage` types.

`images/` (`RemoteImageProviders`) implements `ImageProviderPort` for OpenAI/Custom, OpenRouter (with chat-completions fallback), Gemini, Stability, xAI, NanoGPT, Pollinations, LiteRouter, Automatic1111, Diffusers, and ComfyUI workflows.
