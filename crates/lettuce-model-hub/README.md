# lettuce-model-hub

Model discovery, revision pinning, verified resumable downloads, installed-artifact manifests, GGUF header inspection, and download runnability planning.

This crate does not load or run models. `hugging_face.rs` builds Hugging Face requests, downloads write into `lettuce-platform`'s `ConfinedInstallStore`, and `lettuce-app` hands verified paths to the runtimes.

Every managed download is pinned to an immutable 40-hex commit, file path, byte size, and digest (LFS SHA-256 or Git blob hash). Files land under per-revision directories so updates never overwrite files a running model has open, and runtime resolution re-checks size and BLAKE3 before exposing a native path.

Main pieces:
- `hugging_face.rs`: search/browse plans (LLM GGUF with sharded-file grouping, image repos), author/repo/README/tree/whoami parsers, quantization/imatrix/MTP detection, revision pinning, and typed `HfFailure` errors.
- `pinned_artifact.rs`: resumable download store used by GGUF, image bundle, CivitAI, ONNX Runtime, diffusion, embedding, and Thymos installers.
- Bundled model stores for embeddings (`LettuceEmbV4`, `LettuceEidosV5`), companion emotion (`CompanionEmotionInstallStore` for Lettuce Thymos), Whisper (`WhisperInstallStore`), and Kokoro (`KokoroAssetStore`, `KokoroInstallStore` with Android eSpeak data extraction, `KokoroVoiceInstallStore`).
- `gguf_runnability.rs`, `gguf_preview.rs`, `download_planner.rs`: GGUF header/tensor-index parsing, runnability/headroom/context scoring (formulas frozen), and remote Ollama Sprout `/specs` parsing.
