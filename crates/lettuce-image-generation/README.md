# lettuce-image-generation

Image generation domain types, prompt/LoRA composition, input image preparation, playground history, Hugging Face bundle and CivitAI rules, and the local `stable-diffusion.cpp` runtime.

Remote image providers (OpenAI, OpenRouter, Gemini, Stability, ComfyUI, etc.) live in `lettuce-providers`; job admission and usage recording live in `lettuce-app`. Both local and remote backends implement `ImageProviderPort`.

## Requests and preparation

`request.rs` and `profile.rs` define `ImageGenerationRequest`, `ImageGenerationRecord`, `ImageGenerationRepository`, and `resolve_image_profile`. `prompt.rs` merges per-request LoRAs over model base LoRAs, extracts deduplicated trigger keywords, and builds `pre_prompt + keywords + prompt`. `input_images.rs` (`shrink_for_upload`) applies EXIF orientation, resizes images past 2048 px or 4 MiB (PNG if transparent, otherwise JPEG 90/82/74), and scales masks to match. `media.rs` ingests validated outputs into `lettuce-media`, dropping invalid outputs and failing only if none survive.

## Local stable-diffusion.cpp (`sd_runtime`)

`LocalDiffusionEngine` (`server.rs`) manages a local `sd-server` process behind `ImageProviderPort`. It reuses the running process while `(model, build, policy)` is unchanged, polls jobs every 500 ms, retries once with `--offload-to-cpu` on OOM under auto policy, and runs behind a single execution gate. `lettuce-app` wires mutual exclusion with `llama.cpp` so they never fight over VRAM.

The rest of `sd_runtime` covers the bundled 8-profile model catalog (`resources/stable-diffusion-cpp-catalog.json`), upstream GitHub engine releases, per-build GPU policies, fit estimates, LoRA safetensors/CivitAI metadata discovery and FLUX.2 Klein tensor alias caching, `sd-cli` upscaling, and runnability probes.

`hf_bundle.rs` defines rules for assembling multi-file local image models from Hugging Face (hard-linking verified shared components across bundles), `civitai.rs` handles LoRA browsing and Pure Mode NSFW filtering, and `playground.rs` holds playground history types.
