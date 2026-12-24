use std::{fmt, sync::Arc};

use async_trait::async_trait;
use lettuce_jobs::handle::CancellationToken;
use lettuce_model_hub::{
    KokoroInstallError, KokoroInstallStore, KokoroModelVariant, KokoroVoiceInstallStore,
    kokoro_platform_allows_variant,
};
use lettuce_platform::{EspeakNgError, EspeakPhonemizer};
use lettuce_settings::SecretValue;
use lettuce_speech::{
    AudioProviderConfig, AudioProviderKind, KokoroPhonemizationError, KokoroPhonemizationInput,
    KokoroRuntimeError, KokoroVoiceBlendSpec, KokoroVoiceError, OnnxRuntimeCommitted,
    RuntimeSynthesis, SynthesisRequest, TtsRuntime, TtsRuntimeError, kokoro_voice_language,
    parse_kokoro_lexicon,
};
use serde::Deserialize;

use crate::{
    KokoroNativeSynthesisCoordinator, KokoroNativeSynthesisError, KokoroPhonemizationCoordinator,
    KokoroPhonemizationCoordinatorError, KokoroVoiceBlendCoordinator,
    KokoroVoiceBlendCoordinatorError,
};

pub struct ApplicationTtsRuntime {
    remote: Arc<dyn TtsRuntime>,
    kokoro: Arc<dyn TtsRuntime>,
}

impl ApplicationTtsRuntime {
    #[must_use]
    pub fn new(remote: Arc<dyn TtsRuntime>, kokoro: Arc<dyn TtsRuntime>) -> Self {
        Self { remote, kokoro }
    }
}

impl fmt::Debug for ApplicationTtsRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApplicationTtsRuntime")
    }
}

#[async_trait]
impl TtsRuntime for ApplicationTtsRuntime {
    async fn synthesize(
        &self,
        request: &SynthesisRequest,
        credential: Option<&SecretValue>,
        cancellation: &CancellationToken,
    ) -> Result<RuntimeSynthesis, TtsRuntimeError> {
        let runtime = if request.provider.config.provider_kind() == AudioProviderKind::Kokoro {
            &self.kokoro
        } else {
            &self.remote
        };
        runtime.synthesize(request, credential, cancellation).await
    }
}

/// The committed ONNX Runtime a Kokoro session needs, committed on first
/// use when nothing else committed it yet.
#[async_trait]
pub trait KokoroOnnxRuntimeProvider: Send + Sync {
    async fn committed(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<OnnxRuntimeCommitted, TtsRuntimeError>;
}

pub struct KokoroTtsRuntime {
    models: KokoroInstallStore,
    voices: KokoroVoiceInstallStore,
    phonemizer: Arc<dyn EspeakPhonemizer>,
    onnx_runtime: Arc<dyn KokoroOnnxRuntimeProvider>,
    native: Arc<KokoroNativeSynthesisCoordinator>,
}

impl KokoroTtsRuntime {
    #[must_use]
    pub fn new(
        models: KokoroInstallStore,
        voices: KokoroVoiceInstallStore,
        phonemizer: Arc<dyn EspeakPhonemizer>,
        onnx_runtime: Arc<dyn KokoroOnnxRuntimeProvider>,
    ) -> Self {
        Self {
            native: Arc::new(KokoroNativeSynthesisCoordinator::new(models.clone())),
            models,
            voices,
            phonemizer,
            onnx_runtime,
        }
    }
    pub(crate) fn with_cache(
        mut self,
        manager: Arc<crate::onnx_models::OnnxModelManager>,
        settings: Arc<dyn lettuce_settings::DeviceSettingsStore>,
    ) -> Self {
        self.native = Arc::new(KokoroNativeSynthesisCoordinator::with_cache(
            self.models.clone(),
            manager,
            Some(settings),
        ));
        self
    }
}

impl fmt::Debug for KokoroTtsRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("KokoroTtsRuntime")
    }
}

#[async_trait]
impl TtsRuntime for KokoroTtsRuntime {
    async fn synthesize(
        &self,
        request: &SynthesisRequest,
        credential: Option<&SecretValue>,
        cancellation: &CancellationToken,
    ) -> Result<RuntimeSynthesis, TtsRuntimeError> {
        if !matches!(request.provider.config, AudioProviderConfig::Kokoro { .. })
            || credential.is_some()
        {
            return Err(TtsRuntimeError::Rejected {
                reason: "request is not a Kokoro request or carries a credential",
            });
        }
        if cancellation.is_cancelled() {
            return Err(TtsRuntimeError::Cancelled);
        }
        let variant = KokoroModelVariant::parse(&request.model_id).map_err(|_| {
            TtsRuntimeError::Rejected {
                reason: "model id is not a known Kokoro model variant",
            }
        })?;
        if !kokoro_platform_allows_variant(variant) {
            return Err(TtsRuntimeError::Rejected {
                reason: "model variant is not allowed on this platform",
            });
        }
        let specs = parse_voice_blend(&request.voice_id)?;
        let speed = parse_speed(request.prompt.as_deref());
        let text = request.text.clone();
        let models = self.models.clone();
        let native = self.native.clone();
        let voices = self.voices.clone();
        let phonemizer = Arc::clone(&self.phonemizer);
        let runtime = self
            .onnx_runtime
            .committed(cancellation)
            .await
            .map_err(|error| {
                if error == TtsRuntimeError::Cancelled {
                    error
                } else {
                    TtsRuntimeError::OnnxMissing
                }
            })?;
        let cancellation = cancellation.clone();
        tokio::task::spawn_blocking(move || {
            let model = models
                .recorded_model(variant)
                .map_err(map_lexicon_store_error)?;
            let voice = KokoroVoiceBlendCoordinator::new(voices)
                .blend_installed(&specs)
                .map_err(map_voice_error)?;
            let primary_voice = voice
                .normalized_specs()
                .first()
                .ok_or(TtsRuntimeError::Rejected {
                    reason: "voice blend has no voices",
                })?
                .voice_id
                .clone();
            let lexicon = models
                .materialize_lexicon()
                .map_err(map_lexicon_store_error)?
                .map(|material| {
                    parse_kokoro_lexicon(material.bytes(), kokoro_voice_language(&primary_voice))
                })
                .transpose()
                .map_err(|error| {
                    tracing::warn!(%error, "Kokoro lexicon could not be parsed");
                    TtsRuntimeError::Rejected {
                        reason: "Kokoro lexicon could not be parsed",
                    }
                })?
                .unwrap_or_default();
            let phonemization = KokoroPhonemizationCoordinator::new(models.clone())
                .phonemize(
                    &model,
                    phonemizer.as_ref(),
                    &KokoroPhonemizationInput {
                        voice_id: primary_voice,
                        text,
                        lexicon,
                    },
                )
                .map_err(map_phonemization_error)?;
            let bytes = native
                .synthesize(
                    &model,
                    runtime,
                    &phonemization,
                    &voice,
                    speed,
                    &cancellation,
                )
                .map_err(map_native_error)?;
            Ok(RuntimeSynthesis {
                bytes,
                declared_mime_type: "audio/wav".to_owned(),
            })
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "Kokoro synthesis task failed");
            TtsRuntimeError::Failed {
                reason: "Kokoro synthesis task failed",
            }
        })?
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedVoiceBlend {
    voice_id: String,
    weight: f32,
}

fn parse_voice_blend(value: &str) -> Result<Vec<KokoroVoiceBlendSpec>, TtsRuntimeError> {
    if value.starts_with('[') {
        let entries = serde_json::from_str::<Vec<PersistedVoiceBlend>>(value).map_err(|error| {
            tracing::warn!(%error, "voice blend is not valid JSON");
            TtsRuntimeError::Rejected {
                reason: "voice blend is not valid JSON",
            }
        })?;
        return Ok(entries
            .into_iter()
            .filter(|entry| entry.weight > 0.0)
            .map(|entry| KokoroVoiceBlendSpec {
                voice_id: entry.voice_id,
                weight: entry.weight,
            })
            .collect());
    }
    Ok(vec![KokoroVoiceBlendSpec {
        voice_id: value.to_owned(),
        weight: 1.0,
    }])
}

fn parse_speed(prompt: Option<&str>) -> f32 {
    prompt
        .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
        .and_then(|value| value.get("speed").and_then(serde_json::Value::as_f64))
        .map(|value| value as f32)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(1.0)
}

fn map_voice_error(error: KokoroVoiceBlendCoordinatorError) -> TtsRuntimeError {
    match error {
        KokoroVoiceBlendCoordinatorError::Install(
            KokoroInstallError::Mismatch { reason }
            | KokoroInstallError::InvalidArtifact { reason }
            | KokoroInstallError::Unreadable { reason },
        ) => TtsRuntimeError::Failed { reason },
        KokoroVoiceBlendCoordinatorError::Install(KokoroInstallError::InvalidManifest {
            reason,
        })
        | KokoroVoiceBlendCoordinatorError::Voice(
            KokoroVoiceError::InvalidBlend { reason }
            | KokoroVoiceError::InvalidVoiceData { reason },
        ) => TtsRuntimeError::Rejected { reason },
        KokoroVoiceBlendCoordinatorError::Voice(KokoroVoiceError::MissingVoice { .. })
        | KokoroVoiceBlendCoordinatorError::MissingDescriptor
        | KokoroVoiceBlendCoordinatorError::MissingAssets => TtsRuntimeError::VoiceMissing,
        KokoroVoiceBlendCoordinatorError::Install(KokoroInstallError::Platform(error)) => {
            tracing::warn!(%error, "Kokoro voice storage is unavailable");
            TtsRuntimeError::Unavailable {
                reason: "Kokoro voice storage is unavailable",
            }
        }
    }
}

fn map_lexicon_store_error(error: KokoroInstallError) -> TtsRuntimeError {
    match error {
        KokoroInstallError::Platform(error) => {
            tracing::warn!(%error, "Kokoro lexicon storage is unavailable");
            TtsRuntimeError::Unavailable {
                reason: "Kokoro lexicon storage is unavailable",
            }
        }
        KokoroInstallError::InvalidManifest { reason } => TtsRuntimeError::Rejected { reason },
        KokoroInstallError::Mismatch { reason }
        | KokoroInstallError::Unreadable { reason }
        | KokoroInstallError::InvalidArtifact { reason } => TtsRuntimeError::Failed { reason },
    }
}

fn map_phonemization_error(error: KokoroPhonemizationCoordinatorError) -> TtsRuntimeError {
    match error {
        KokoroPhonemizationCoordinatorError::Install(KokoroInstallError::InvalidManifest {
            reason,
        })
        | KokoroPhonemizationCoordinatorError::Phonemization(
            KokoroPhonemizationError::InvalidInput { reason }
            | KokoroPhonemizationError::InvalidLexicon { reason },
        ) => TtsRuntimeError::Rejected { reason },
        KokoroPhonemizationCoordinatorError::Phonemization(
            KokoroPhonemizationError::LimitExceeded,
        ) => TtsRuntimeError::Rejected {
            reason: "phonemization exceeds its token limit",
        },
        KokoroPhonemizationCoordinatorError::MissingAssets => TtsRuntimeError::ModelMissing,
        KokoroPhonemizationCoordinatorError::Phonemization(KokoroPhonemizationError::Process(
            error @ EspeakNgError::Unavailable { .. },
        )) => {
            tracing::warn!(%error, "eSpeak NG is unavailable");
            TtsRuntimeError::EspeakMissing
        }
        KokoroPhonemizationCoordinatorError::Install(KokoroInstallError::Platform(error)) => {
            tracing::warn!(%error, "Kokoro model storage is unavailable");
            TtsRuntimeError::Unavailable {
                reason: "Kokoro model storage is unavailable",
            }
        }
        KokoroPhonemizationCoordinatorError::Install(
            KokoroInstallError::Mismatch { reason }
            | KokoroInstallError::Unreadable { reason }
            | KokoroInstallError::InvalidArtifact { reason },
        ) => TtsRuntimeError::Failed { reason },
        KokoroPhonemizationCoordinatorError::Phonemization(KokoroPhonemizationError::Process(
            error,
        )) => {
            tracing::warn!(%error, "eSpeak NG phonemization failed");
            TtsRuntimeError::Failed {
                reason: "eSpeak NG phonemization failed",
            }
        }
    }
}

fn map_native_error(error: KokoroNativeSynthesisError) -> TtsRuntimeError {
    match error {
        KokoroNativeSynthesisError::Runtime(KokoroRuntimeError::Cancelled) => {
            TtsRuntimeError::Cancelled
        }
        KokoroNativeSynthesisError::Runtime(KokoroRuntimeError::InvalidInput { reason }) => {
            TtsRuntimeError::Rejected { reason }
        }
        KokoroNativeSynthesisError::MissingAssets => TtsRuntimeError::ModelMissing,
        KokoroNativeSynthesisError::Install(KokoroInstallError::Platform(error)) => {
            tracing::warn!(%error, "Kokoro model storage is unavailable");
            TtsRuntimeError::Unavailable {
                reason: "Kokoro model storage is unavailable",
            }
        }
        KokoroNativeSynthesisError::Runtime(KokoroRuntimeError::Unavailable { reason }) => {
            TtsRuntimeError::Unavailable { reason }
        }
        KokoroNativeSynthesisError::Install(KokoroInstallError::InvalidManifest { reason }) => {
            TtsRuntimeError::Rejected { reason }
        }
        KokoroNativeSynthesisError::Install(
            KokoroInstallError::Mismatch { reason }
            | KokoroInstallError::Unreadable { reason }
            | KokoroInstallError::InvalidArtifact { reason },
        )
        | KokoroNativeSynthesisError::Runtime(
            KokoroRuntimeError::ModelLoad { reason }
            | KokoroRuntimeError::InvalidModel { reason }
            | KokoroRuntimeError::Inference { reason }
            | KokoroRuntimeError::InvalidOutput { reason }
            | KokoroRuntimeError::LimitExceeded { reason }
            | KokoroRuntimeError::CancellationMonitor { reason },
        ) => TtsRuntimeError::Failed { reason },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use lettuce_platform::EspeakNgError;
    use lettuce_settings::SecretOwnerId;
    use lettuce_types::{AssetId, AudioProviderId, RequestId, Revision, TimestampMillis};

    use super::*;

    struct CountingPhonemizer(AtomicUsize);

    impl EspeakPhonemizer for CountingPhonemizer {
        fn phonemize(&self, _: &str, _: &str) -> Result<String, EspeakNgError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok("həlˈoʊ".to_owned())
        }
    }

    struct RecordingRuntime {
        calls: Arc<AtomicUsize>,
        bytes: &'static [u8],
    }

    #[async_trait]
    impl TtsRuntime for RecordingRuntime {
        async fn synthesize(
            &self,
            _: &SynthesisRequest,
            _: Option<&SecretValue>,
            _: &CancellationToken,
        ) -> Result<RuntimeSynthesis, TtsRuntimeError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(RuntimeSynthesis {
                bytes: self.bytes.to_vec(),
                declared_mime_type: "audio/wav".to_owned(),
            })
        }
    }

    fn request() -> SynthesisRequest {
        SynthesisRequest {
            id: RequestId::new(),
            provider: lettuce_speech::AudioProvider {
                id: AudioProviderId::new(),
                secret_owner_id: SecretOwnerId::new(),
                label: "Local speech".to_owned(),
                api_key_ref: None,
                config: AudioProviderConfig::Kokoro {
                    variant: Some("int8".to_owned()),
                },
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            model_id: "int8".to_owned(),
            voice_id: "af_heart".to_owned(),
            prompt: Some(r#"{"speed":1.25}"#.to_owned()),
            text: "Hello".to_owned(),
            output_asset_id: AssetId::new(),
            output_policy: lettuce_speech::TtsOutputPolicy::Retained,
            created_at: TimestampMillis::new(1),
        }
    }

    #[test]
    fn preserves_legacy_voice_and_speed_documents() {
        let specs = parse_voice_blend(
            r#"[{"voiceId":"af_heart","weight":2.0},{"voiceId":"bf_emma","weight":0.0}]"#,
        )
        .expect("voice blend");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].voice_id, "af_heart");
        assert_eq!(specs[0].weight, 2.0);
        assert_eq!(parse_speed(Some(r#"{"speed":1.25}"#)), 1.25);
        assert_eq!(parse_speed(Some(r#"{"speed":-1}"#)), 1.0);
        assert_eq!(parse_speed(Some("invalid")), 1.0);
    }

    struct CommittedRuntime;

    /// Hands out runtime evidence without a committed environment, which is
    /// sound in these tests because each one fails before a Kokoro session
    /// is built.
    #[async_trait]
    impl KokoroOnnxRuntimeProvider for CommittedRuntime {
        async fn committed(
            &self,
            _cancellation: &CancellationToken,
        ) -> Result<OnnxRuntimeCommitted, TtsRuntimeError> {
            Ok(unsafe { OnnxRuntimeCommitted::after_process_commit() })
        }
    }

    struct FailingRuntime(AtomicUsize);

    #[async_trait]
    impl KokoroOnnxRuntimeProvider for FailingRuntime {
        async fn committed(
            &self,
            _cancellation: &CancellationToken,
        ) -> Result<OnnxRuntimeCommitted, TtsRuntimeError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(TtsRuntimeError::Unavailable {
                reason: "simulated failure",
            })
        }
    }

    #[tokio::test]
    async fn an_onnx_runtime_that_cannot_start_is_unavailable_before_any_work() {
        let root = std::env::temp_dir().join(format!(
            "kokoro-tts-ort-{}",
            lettuce_types::OperationId::new()
        ));
        let phonemizer = Arc::new(CountingPhonemizer(AtomicUsize::new(0)));
        let onnx_runtime = Arc::new(FailingRuntime(AtomicUsize::new(0)));
        let runtime = KokoroTtsRuntime::new(
            KokoroInstallStore::open(&root).expect("model store"),
            KokoroVoiceInstallStore::open(&root).expect("voice store"),
            phonemizer.clone(),
            onnx_runtime.clone(),
        );
        assert!(matches!(
            runtime
                .synthesize(&request(), None, &CancellationToken::new())
                .await,
            Err(TtsRuntimeError::OnnxMissing)
        ));
        assert_eq!(onnx_runtime.0.load(Ordering::Relaxed), 1);
        assert_eq!(phonemizer.0.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn a_missing_voice_is_typed_before_phonemization() {
        let root = std::env::temp_dir().join(format!(
            "kokoro-tts-runtime-{}",
            lettuce_types::OperationId::new()
        ));
        let phonemizer = Arc::new(CountingPhonemizer(AtomicUsize::new(0)));
        let runtime = KokoroTtsRuntime::new(
            KokoroInstallStore::open(&root).expect("model store"),
            KokoroVoiceInstallStore::open(&root).expect("voice store"),
            phonemizer.clone(),
            Arc::new(CommittedRuntime),
        );

        assert!(matches!(
            runtime
                .synthesize(&request(), None, &CancellationToken::new())
                .await,
            Err(TtsRuntimeError::VoiceMissing)
        ));
        assert_eq!(phonemizer.0.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn malformed_lexicon_fails_before_espeak_and_onnx() {
        let root = std::env::temp_dir().join(format!(
            "kokoro-tts-lexicon-{}",
            lettuce_types::OperationId::new()
        ));
        let voice_bytes = std::iter::repeat_n(2.5_f32, lettuce_speech::KOKORO_STYLE_DIMENSIONS)
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        let remote = lettuce_model_hub::RemoteKokoroVoice::pinned(
            "af_heart",
            lettuce_model_hub::KOKORO_SOURCE_REVISION,
            u64::try_from(voice_bytes.len()).expect("voice size"),
            "e3389576be529aa72dbdaf5de49605c383ac1e6c91815e735500bf362260cc2c",
        )
        .expect("remote voice");
        let voices = KokoroVoiceInstallStore::open(&root).expect("voice store");
        let lettuce_model_hub::KokoroVoicePreparation::Download(mut download) =
            voices.prepare(remote).expect("voice preparation")
        else {
            panic!("expected voice download");
        };
        download.append(&voice_bytes).expect("voice bytes");
        download.finish().expect("installed voice");
        std::fs::write(root.join("lexicon.json"), b"not JSON").expect("lexicon");
        let phonemizer = Arc::new(CountingPhonemizer(AtomicUsize::new(0)));
        let runtime = KokoroTtsRuntime::new(
            KokoroInstallStore::open(&root).expect("model store"),
            voices,
            phonemizer.clone(),
            Arc::new(CommittedRuntime),
        );

        assert!(matches!(
            runtime
                .synthesize(&request(), None, &CancellationToken::new())
                .await,
            Err(TtsRuntimeError::Rejected { .. })
        ));
        assert_eq!(phonemizer.0.load(Ordering::Relaxed), 0);
        assert!(root.join("lexicon.json").exists());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn application_runtime_routes_kokoro_without_remote_dispatch() {
        let remote_calls = Arc::new(AtomicUsize::new(0));
        let kokoro_calls = Arc::new(AtomicUsize::new(0));
        let runtime = ApplicationTtsRuntime::new(
            Arc::new(RecordingRuntime {
                calls: remote_calls.clone(),
                bytes: b"remote",
            }),
            Arc::new(RecordingRuntime {
                calls: kokoro_calls.clone(),
                bytes: b"kokoro",
            }),
        );

        let output = runtime
            .synthesize(&request(), None, &CancellationToken::new())
            .await
            .expect("Kokoro synthesis");

        assert_eq!(output.bytes, b"kokoro");
        assert_eq!(kokoro_calls.load(Ordering::Relaxed), 1);
        assert_eq!(remote_calls.load(Ordering::Relaxed), 0);
    }
}
