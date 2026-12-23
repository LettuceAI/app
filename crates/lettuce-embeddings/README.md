# lettuce-embeddings

Local ONNX runtimes for text embeddings (Lettuce v4 and Eidos v5), similarity calibration, the companion emotion classifier (Lettuce Thymos), the memory embedding projection port, and ONNX Runtime library setup.

Verified model files come from `lettuce-model-hub`; this crate never downloads models itself. Scheduling lives in `lettuce-app` and SQLite storage in `lettuce-database`.

`OnnxEmbeddingRuntime` (`onnx.rs`) runs both v4 (2048 tokens, raw cosine) and Eidos v5 (4096 tokens, affine calibration from `calibration.json` in `calibration.rs`), with Matryoshka truncation (64, 128, 256, 512, or 768 dims) and explicit sequence truncation. `OnnxEmotionClassifier` (`emotion.rs`) runs Thymos over sliding 96-token windows (stride 70) using per-class thresholds from `labels.json`. Both run on the CPU execution provider with cooperative cancellation checks.

`projection.rs` defines `MemoryEmbeddingRepository` for stored memory vectors. Vectors are rebuildable derived data keyed by vector-space label (`v4`/`v5`) and exact source text, so stale projections never affect retrieval.

`ort_runtime.rs` locates, installs (SHA-256 pinned archive), and initializes the single process-wide `ort` environment shared by embeddings, Thymos, and Kokoro (`lettuce-speech`). On macOS, the host drains active sessions before exit so `ort` tears down cleanly.
