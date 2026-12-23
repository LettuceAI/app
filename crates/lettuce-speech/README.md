# lettuce-speech

Speech-to-text (Whisper and the ASR learning library) and text-to-speech (remote TTS adapters and local Kokoro ONNX).

Audio always enters and leaves as managed `lettuce-media` assets, models come verified from `lettuce-model-hub`, HTTP goes through `lettuce-network`, credentials stay behind `lettuce-settings::SecretRef`, and persistence lives in `lettuce-database`.

## ASR

`asr.rs` defines transcription requests, results, repository traits, and WAV decoding (up to 30 min PCM, downmixed and resampled to 16 kHz). `whisper_runtime.rs` wraps `whisper-rs` (with optional CUDA/ROCm/Vulkan/Metal features), caches loaded contexts by model hash and device settings, and wires `CancellationToken` into whisper.cpp's abort callback.

`learning.rs` stores user-taught vocabulary (fed into Whisper's prompt within a 24-term / 240-byte budget), word-boundary correction rules, ignored suggestions, and voice examples. It derives correction suggestions from user transcript edits using LCS diffing and promotes accepted pairs from conversation to project to global scope.

## TTS

`tts.rs`, `tts_catalog.rs`, `tts_discovery.rs`, and `voice_design.rs` cover six provider kinds (`OpenAiCompatible`, `ElevenLabs`, `FishAudio`, `FishSpeech`, `Gemini`, `Kokoro`), `UserVoice` records, voice discovery/search, credential checks, ElevenLabs voice design, and `SpeechCacheRepository` for reusing retained syntheses.

`remote_tts.rs` dispatches remote synthesis requests over a shared network client. Local Kokoro runs in three stages: markdown/IPA/lexicon normalization + batched eSpeak NG phonemization via `lettuce-platform` (`kokoro_phonemizer.rs`), 256-float style-table blending (`kokoro_voice.rs`), and chunked ONNX inference producing 24 kHz mono PCM16 WAV (`kokoro_runtime.rs`). Kokoro requires `OnnxRuntimeCommitted` evidence from `lettuce-embeddings` before loading.
