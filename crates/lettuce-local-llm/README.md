# lettuce-local-llm

In-process `llama.cpp` runtime: GPU offload planning, context sizing and fit previews, model loading, chat template prompt building, sampling, speculative decoding (MTP and DFlash), and single-worker generation.

This crate knows nothing about conversations or persistence. `lettuce-providers` (`llama_cpp.rs`) turns chat requests into `LlamaGenerationRequest`, and `lettuce-app` (`models/local_llama.rs`) implements `LlamaHost` for runtime reports, metrics, and UI events.

Desktop builds link the pinned `MegalithOfficial/llama-cpp-rs` fork (`llama-cpp-2` with `mtmd` and optional `cuda`, `cuda-no-vmm`, `rocm`, `vulkan`, `metal` features). Mobile builds compile out the native bindings and keep only the pure planning, preview, request, and tool-call modules.

## Layout

- `offload`, `context`, `context_preview`, `context_info`: GPU layer offload planning, KV geometry (SWA, shared KV layers, separate K/V cache types), multi-GPU splits, OOM fallback ladder, and editor/HF fit estimates.
- `llama`, `hardware`: process-wide backend, cached GGUF metadata and `project_memory` projections, RAM and GPU/DXGI/iGPU memory detection.
- `engine`, `generation`, `model_files`: model slot lifecycle, 1 GiB LRU hot prompt cache, single `lettuce-llama` worker thread, and `ModelFileRegistry` (blocks models-folder moves while files are held or queued).
- `prompt`, `sampler`, `sampler_profile`, `tool_calls`: chat template resolution (override -> embedded GGUF -> preset, including Gemma 4 forced thinking and Muse templates), sampler chain with grammar-checked tool calling, and inline tool-call recovery.
- `mtp`, `dflash`: speculative decoding for bundled/external NextN MTP drafts and DFlash / DFlash2 / DSpark drafters.

The offload planner and context-sizing formulas are frozen against measured `llama.cpp` behavior; don't tweak constants without checking the parity tests. Ignored real-model tests (`LETTUCE_PLAN_MODEL`, `LETTUCE_DFLASH_MODEL`, `LETTUCE_DSPARK_MODEL`) can be run locally against real GGUF files.
