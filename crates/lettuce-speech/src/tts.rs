use async_trait::async_trait;
use lettuce_jobs::handle::CancellationToken;
use lettuce_media::{
    AssetKind, AssetOrigin, AssetProvenanceV1, IngestRequest, LocalMediaBlobStore,
    MediaAssetRepository, MediaBlobRepository, MediaStoreError, RetentionClass,
};
use lettuce_settings::{SecretOwnerId, SecretRef, SecretValue};
use lettuce_types::{
    AssetId, AudioProviderId, ContentHash, JobId, MediaBlobId, ProviderAccountId, RequestId,
    Revision, TimestampMillis, VoiceProfileId,
};
use serde::{Deserialize, Serialize};

const MAX_LABEL_BYTES: usize = lettuce_types::limits::MAX_LABEL_BYTES;
const MAX_VALUE_BYTES: usize = 4096;
const MAX_PROMPT_BYTES: usize = 1024 * 1024;
const MAX_SYNTHESIS_TEXT_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioProviderKind {
    GeminiTts,
    Elevenlabs,
    FishTts,
    FishSpeech,
    OpenAiTts,
    OpenRouterTts,
    NanoGptTts,
    GeminiAudio,
    Kokoro,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AudioProviderConfig {
    Gemini {
        project_id: Option<String>,
        location: String,
    },
    Elevenlabs,
    FishTts,
    FishSpeech {
        base_url: Option<String>,
        request_path: Option<String>,
    },
    OpenAiCompatible {
        base_url: Option<String>,
        request_path: Option<String>,
    },
    OpenRouter {
        provider_account_id: ProviderAccountId,
    },
    NanoGpt {
        provider_account_id: ProviderAccountId,
    },
    GeminiAudio {
        provider_account_id: ProviderAccountId,
    },
    Kokoro {
        variant: Option<String>,
    },
}

impl AudioProviderConfig {
    #[must_use]
    pub const fn provider_kind(&self) -> AudioProviderKind {
        match self {
            Self::Gemini { .. } => AudioProviderKind::GeminiTts,
            Self::Elevenlabs => AudioProviderKind::Elevenlabs,
            Self::FishTts => AudioProviderKind::FishTts,
            Self::FishSpeech { .. } => AudioProviderKind::FishSpeech,
            Self::OpenAiCompatible { .. } => AudioProviderKind::OpenAiTts,
            Self::OpenRouter { .. } => AudioProviderKind::OpenRouterTts,
            Self::NanoGpt { .. } => AudioProviderKind::NanoGptTts,
            Self::GeminiAudio { .. } => AudioProviderKind::GeminiAudio,
            Self::Kokoro { .. } => AudioProviderKind::Kokoro,
        }
    }

    /// Where this provider's API lives. Linked providers use the address of
    /// their account and the local engine has none.
    #[must_use]
    pub fn endpoint(&self) -> Option<String> {
        match self {
            Self::Elevenlabs => Some("https://api.elevenlabs.io".to_owned()),
            Self::FishTts => Some("https://api.fish.audio".to_owned()),
            Self::Gemini { location, .. } if location == "global" => {
                Some("https://aiplatform.googleapis.com".to_owned())
            }
            Self::Gemini { location, .. } => {
                Some(format!("https://{location}-aiplatform.googleapis.com"))
            }
            Self::FishSpeech { base_url, .. } => Some(
                base_url
                    .clone()
                    .unwrap_or_else(|| "http://127.0.0.1:8080".to_owned()),
            ),
            Self::OpenAiCompatible { base_url, .. } => base_url.clone(),
            Self::OpenRouter { .. }
            | Self::NanoGpt { .. }
            | Self::GeminiAudio { .. }
            | Self::Kokoro { .. } => None,
        }
    }

    #[must_use]
    pub const fn linked_provider_account_id(&self) -> Option<ProviderAccountId> {
        match self {
            Self::OpenRouter {
                provider_account_id,
            }
            | Self::NanoGpt {
                provider_account_id,
            }
            | Self::GeminiAudio {
                provider_account_id,
            } => Some(*provider_account_id),
            _ => None,
        }
    }

    fn validate(&self) -> Result<(), TtsConfigurationError> {
        match self {
            Self::Gemini {
                project_id,
                location,
            } => {
                validate_optional(project_id)?;
                validate_required(location, MAX_LABEL_BYTES)
            }
            Self::FishSpeech {
                base_url,
                request_path,
            }
            | Self::OpenAiCompatible {
                base_url,
                request_path,
            } => {
                validate_optional(base_url)?;
                validate_optional(request_path)
            }
            Self::Kokoro { variant } => validate_optional(variant),
            Self::Elevenlabs
            | Self::FishTts
            | Self::OpenRouter { .. }
            | Self::NanoGpt { .. }
            | Self::GeminiAudio { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioProvider {
    pub id: AudioProviderId,
    pub secret_owner_id: SecretOwnerId,
    pub label: String,
    pub api_key_ref: Option<SecretRef>,
    pub config: AudioProviderConfig,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

impl AudioProvider {
    pub fn validate(&self) -> Result<(), TtsConfigurationError> {
        validate_required(&self.label, MAX_LABEL_BYTES)?;
        self.config.validate()?;
        if self.created_at > self.updated_at
            || (matches!(
                self.config.provider_kind(),
                AudioProviderKind::Kokoro
                    | AudioProviderKind::OpenRouterTts
                    | AudioProviderKind::NanoGptTts
                    | AudioProviderKind::GeminiAudio
            ) && self.api_key_ref.is_some())
        {
            return Err(TtsConfigurationError::InvalidData {
                reason: "timestamps are out of order or a keyless provider carries an api key",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserVoice {
    pub id: VoiceProfileId,
    pub provider_id: AudioProviderId,
    pub name: String,
    pub model_id: String,
    pub voice_id: String,
    pub prompt: Option<String>,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

impl UserVoice {
    pub fn validate(&self) -> Result<(), TtsConfigurationError> {
        validate_required(&self.name, MAX_LABEL_BYTES)?;
        validate_required(&self.model_id, MAX_VALUE_BYTES)?;
        validate_required(&self.voice_id, MAX_VALUE_BYTES)?;
        if let Some(prompt) = &self.prompt
            && (prompt.len() > MAX_PROMPT_BYTES || prompt.contains('\0'))
        {
            return Err(TtsConfigurationError::InvalidData {
                reason: "prompt is oversized or contains a nul",
            });
        }
        if self.created_at > self.updated_at {
            return Err(TtsConfigurationError::InvalidData {
                reason: "configuration timestamps are out of order",
            });
        }
        Ok(())
    }
}

pub trait TtsConfigurationRepository: Send + Sync {
    fn upsert_audio_provider(
        &self,
        provider: AudioProvider,
        expected_revision: Option<Revision>,
    ) -> Result<AudioProvider, TtsConfigurationRepositoryError>;
    fn get_audio_provider(
        &self,
        id: AudioProviderId,
    ) -> Result<Option<AudioProvider>, TtsConfigurationRepositoryError>;
    fn list_audio_providers(&self) -> Result<Vec<AudioProvider>, TtsConfigurationRepositoryError>;
    fn delete_audio_provider(
        &self,
        id: AudioProviderId,
        expected_revision: Revision,
    ) -> Result<AudioProvider, TtsConfigurationRepositoryError>;
    fn upsert_user_voice(
        &self,
        voice: UserVoice,
        expected_revision: Option<Revision>,
    ) -> Result<UserVoice, TtsConfigurationRepositoryError>;
    fn get_user_voice(
        &self,
        id: VoiceProfileId,
    ) -> Result<Option<UserVoice>, TtsConfigurationRepositoryError>;
    fn list_user_voices(&self) -> Result<Vec<UserVoice>, TtsConfigurationRepositoryError>;
    /// Deletes the voice and clears it from every character that speaks with it.
    fn delete_user_voice(
        &self,
        id: VoiceProfileId,
        now: TimestampMillis,
    ) -> Result<(), TtsConfigurationRepositoryError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioProviderCharacterReference {
    pub id: lettuce_types::CharacterId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TtsConfigurationRepositoryError {
    #[error("TTS configuration was not found")]
    NotFound,
    #[error("TTS configuration has a stale revision")]
    StaleRevision,
    #[error("TTS configuration already exists")]
    AlreadyExists,
    #[error("TTS provider does not exist")]
    ProviderMissing,
    #[error("TTS configuration is invalid: {reason}")]
    InvalidData { reason: &'static str },
    #[error("TTS provider is referenced by a character voice preference")]
    InUse {
        characters: Vec<AudioProviderCharacterReference>,
    },
    #[error("TTS configuration storage failed: {reason}")]
    Storage { reason: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TtsConfigurationError {
    #[error("TTS configuration is invalid: {reason}")]
    InvalidData { reason: &'static str },
}

fn validate_required(value: &str, max_bytes: usize) -> Result<(), TtsConfigurationError> {
    if value.is_empty() || value.len() > max_bytes || value.trim() != value || value.contains('\0')
    {
        return Err(TtsConfigurationError::InvalidData {
            reason: "text is empty, oversized, has outer whitespace or contains a nul",
        });
    }
    Ok(())
}

fn validate_optional(value: &Option<String>) -> Result<(), TtsConfigurationError> {
    if let Some(value) = value {
        validate_required(value, MAX_VALUE_BYTES)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TtsOutputPolicy {
    Preview { expires_at: TimestampMillis },
    Retained,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SynthesisRequest {
    pub id: RequestId,
    pub provider: AudioProvider,
    pub model_id: String,
    pub voice_id: String,
    pub prompt: Option<String>,
    pub text: String,
    pub output_asset_id: AssetId,
    pub output_policy: TtsOutputPolicy,
    pub created_at: TimestampMillis,
}

impl SynthesisRequest {
    pub fn validate(&self) -> Result<(), TtsSynthesisValidationError> {
        self.provider.validate().map_err(|error| {
            tracing::warn!(%error, "provider configuration is invalid");
            TtsSynthesisValidationError::InvalidRequest {
                reason: "provider configuration is invalid",
            }
        })?;
        let credential_valid = match self.provider.config.provider_kind() {
            AudioProviderKind::Kokoro
            | AudioProviderKind::OpenRouterTts
            | AudioProviderKind::NanoGptTts
            | AudioProviderKind::GeminiAudio => self.provider.api_key_ref.is_none(),
            AudioProviderKind::FishSpeech => true,
            AudioProviderKind::GeminiTts
            | AudioProviderKind::Elevenlabs
            | AudioProviderKind::FishTts
            | AudioProviderKind::OpenAiTts => self.provider.api_key_ref.is_some(),
        };
        if !credential_valid {
            return Err(TtsSynthesisValidationError::InvalidRequest {
                reason: "provider kind requires an api key reference",
            });
        }
        validate_synthesis_identifier(&self.model_id, MAX_VALUE_BYTES)?;
        validate_synthesis_identifier(&self.voice_id, MAX_VALUE_BYTES)?;
        validate_synthesis_payload(&self.text, MAX_SYNTHESIS_TEXT_BYTES, false)?;
        if let Some(prompt) = &self.prompt {
            validate_synthesis_payload(prompt, MAX_PROMPT_BYTES, true)?;
        }
        if matches!(
            self.output_policy,
            TtsOutputPolicy::Preview { expires_at } if expires_at <= self.created_at
        ) {
            return Err(TtsSynthesisValidationError::InvalidRequest {
                reason: "preview expiry is not after the request creation time",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SynthesisResult {
    pub request_id: RequestId,
    pub audio_asset_id: AssetId,
    pub content_hash: ContentHash,
    pub byte_size: u64,
    pub mime_type: String,
    pub completed_at: TimestampMillis,
}

impl SynthesisResult {
    pub fn validate_for(
        &self,
        request: &SynthesisRequest,
    ) -> Result<(), TtsSynthesisValidationError> {
        if self.request_id != request.id
            || self.audio_asset_id != request.output_asset_id
            || self.byte_size == 0
            || self.byte_size > lettuce_media::MAX_MEDIA_BLOB_BYTES
            || !matches!(
                self.mime_type.as_str(),
                "audio/wav" | "audio/mpeg" | "audio/ogg" | "audio/flac" | "audio/mp4"
            )
            || self.completed_at < request.created_at
        {
            return Err(TtsSynthesisValidationError::InvalidResult {
                reason: "result does not match the request or has an invalid size, mime type or time",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum SynthesisState {
    Pending,
    Succeeded { result: SynthesisResult },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SynthesisRecord {
    pub job_id: JobId,
    pub request: SynthesisRequest,
    pub state: SynthesisState,
}

impl SynthesisRecord {
    pub fn validate(&self) -> Result<(), TtsSynthesisValidationError> {
        self.request.validate()?;
        if let SynthesisState::Succeeded { result } = &self.state {
            result.validate_for(&self.request)?;
        }
        Ok(())
    }
}

pub struct RuntimeSynthesis {
    pub bytes: Vec<u8>,
    pub declared_mime_type: String,
}

impl std::fmt::Debug for RuntimeSynthesis {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeSynthesis")
            .field("byte_size", &self.bytes.len())
            .field("declared_mime_type", &self.declared_mime_type)
            .finish()
    }
}

#[async_trait]
pub trait TtsRuntime: Send + Sync {
    async fn synthesize(
        &self,
        request: &SynthesisRequest,
        credential: Option<&SecretValue>,
        cancellation: &CancellationToken,
    ) -> Result<RuntimeSynthesis, TtsRuntimeError>;
}

pub trait TtsAudioSink: Send + Sync {
    fn ingest(
        &self,
        job_id: JobId,
        request: &SynthesisRequest,
        output: RuntimeSynthesis,
        completed_at: TimestampMillis,
    ) -> Result<SynthesisResult, TtsAudioError>;
}

impl<BR, AR> TtsAudioSink for LocalMediaBlobStore<BR, AR>
where
    BR: MediaBlobRepository,
    AR: MediaAssetRepository,
{
    fn ingest(
        &self,
        job_id: JobId,
        request: &SynthesisRequest,
        output: RuntimeSynthesis,
        completed_at: TimestampMillis,
    ) -> Result<SynthesisResult, TtsAudioError> {
        request.validate()?;
        let retention = match request.output_policy {
            TtsOutputPolicy::Preview { expires_at } => RetentionClass::Temporary { expires_at },
            TtsOutputPolicy::Retained => RetentionClass::Persistent,
        };
        let ingested = self
            .ingest_with_id(
                request.output_asset_id,
                output.bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::SynthesizedSpeech,
                    AssetOrigin::Synthesized,
                    retention,
                    AssetProvenanceV1 {
                        producing_job_id: Some(job_id),
                        source_label: Some("tts".into()),
                        ..AssetProvenanceV1::default()
                    },
                )
                .with_declared_mime_type(output.declared_mime_type),
            )
            .map_err(TtsAudioError::Media)?;
        Ok(SynthesisResult {
            request_id: request.id,
            audio_asset_id: ingested.asset.id,
            content_hash: ingested.blob.content_hash,
            byte_size: ingested.blob.byte_size,
            mime_type: ingested.blob.mime_type,
            completed_at,
        })
    }
}

pub trait SynthesisRepository: Send + Sync {
    fn admit(&self, record: SynthesisRecord) -> Result<SynthesisRecord, SynthesisRepositoryError>;
    fn get(&self, job_id: JobId) -> Result<SynthesisRecord, SynthesisRepositoryError>;
    fn settle(
        &self,
        job_id: JobId,
        result: SynthesisResult,
    ) -> Result<SynthesisRecord, SynthesisRepositoryError>;
}

/// What a reusable synthesis must match: the same provider, model, voice,
/// text and prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynthesisReuseKey {
    pub provider_id: AudioProviderId,
    pub model_id: String,
    pub voice_id: String,
    pub text: String,
    pub prompt: Option<String>,
}

impl SynthesisReuseKey {
    #[must_use]
    pub fn of(request: &SynthesisRequest) -> Self {
        Self {
            provider_id: request.provider.id,
            model_id: request.model_id.clone(),
            voice_id: request.voice_id.clone(),
            text: request.text.clone(),
            prompt: request.prompt.clone(),
        }
    }
}

/// Synthesized audio whose bytes nothing but its synthesis keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedSpeechBlob {
    pub blob_id: MediaBlobId,
    pub byte_size: u64,
}

/// The synthesized speech cache: finished syntheses whose audio is still
/// stored, and the audio that can be dropped because only its synthesis
/// refers to it.
pub trait SpeechCacheRepository: Send + Sync {
    /// The most recently completed synthesis for `key` whose audio is still
    /// stored and not expired at `now`.
    fn find_reusable(
        &self,
        key: &SynthesisReuseKey,
        now: TimestampMillis,
    ) -> Result<Option<SynthesisRecord>, SynthesisRepositoryError>;
    fn cached_blobs(&self) -> Result<Vec<CachedSpeechBlob>, SynthesisRepositoryError>;
    /// Marks the blob's bytes missing if it is still cached audio; `false`
    /// when something else now keeps it.
    fn release(
        &self,
        blob_id: MediaBlobId,
        now: TimestampMillis,
    ) -> Result<bool, SynthesisRepositoryError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TtsSynthesisValidationError {
    #[error("TTS synthesis request is invalid: {reason}")]
    InvalidRequest { reason: &'static str },
    #[error("TTS synthesis result is invalid: {reason}")]
    InvalidResult { reason: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TtsRuntimeError {
    #[error("TTS network is unavailable: {reason}")]
    NetworkUnavailable { reason: &'static str },
    #[error("TTS provider returned HTTP {status}")]
    ProviderUnavailable { status: u16 },
    #[error("TTS provider rejected the request with HTTP {status}")]
    ProviderRejected { status: u16 },
    #[error("TTS synthesis was cancelled")]
    Cancelled,
    #[error("TTS runtime is unavailable: {reason}")]
    Unavailable { reason: &'static str },
    #[error("TTS runtime rejected the request: {reason}")]
    Rejected { reason: &'static str },
    #[error("TTS provider rejected credentials: {reason}")]
    Unauthorized { reason: &'static str },
    #[error("a voice must be selected before synthesis")]
    VoiceRequired,
    #[error("TTS runtime failed: {reason}")]
    Failed { reason: &'static str },
    #[error("the local speech model is not installed")]
    ModelMissing,
    #[error("the local speech voice is not installed")]
    VoiceMissing,
    #[error("the eSpeak NG runtime is not installed")]
    EspeakMissing,
    #[error("the ONNX Runtime is unavailable")]
    OnnxMissing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TtsAudioError {
    #[error("TTS output is invalid")]
    Invalid(#[from] TtsSynthesisValidationError),
    #[error("TTS output media failed: {0}")]
    Media(MediaStoreError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SynthesisRepositoryError {
    #[error("TTS synthesis was not found")]
    NotFound,
    #[error("TTS synthesis conflicts with durable state")]
    Conflict,
    #[error("TTS synthesis data are invalid: {reason}")]
    InvalidData { reason: &'static str },
    #[error("TTS synthesis storage failed: {reason}")]
    Storage { reason: &'static str },
}

fn validate_synthesis_identifier(
    value: &str,
    max_bytes: usize,
) -> Result<(), TtsSynthesisValidationError> {
    if value.is_empty() || value.len() > max_bytes || value.trim() != value || value.contains('\0')
    {
        return Err(TtsSynthesisValidationError::InvalidRequest {
            reason: "identifier is empty, oversized, has outer whitespace or contains a nul",
        });
    }
    Ok(())
}

fn validate_synthesis_payload(
    value: &str,
    max_bytes: usize,
    allow_empty: bool,
) -> Result<(), TtsSynthesisValidationError> {
    if (!allow_empty && value.is_empty()) || value.len() > max_bytes || value.contains('\0') {
        return Err(TtsSynthesisValidationError::InvalidRequest {
            reason: "payload is empty, oversized or contains a nul",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(config: AudioProviderConfig) -> AudioProvider {
        AudioProvider {
            id: AudioProviderId::new(),
            secret_owner_id: SecretOwnerId::new(),
            label: "Primary voice provider".into(),
            api_key_ref: Some(SecretRef::new()),
            config,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        }
    }

    #[test]
    fn all_legacy_provider_kinds_have_typed_configs() {
        let configs = [
            AudioProviderConfig::Gemini {
                project_id: Some("project".into()),
                location: "us-central1".into(),
            },
            AudioProviderConfig::Elevenlabs,
            AudioProviderConfig::FishTts,
            AudioProviderConfig::FishSpeech {
                base_url: Some("https://speech.example".into()),
                request_path: Some("/v1/tts".into()),
            },
            AudioProviderConfig::OpenAiCompatible {
                base_url: Some("https://audio.example".into()),
                request_path: Some("/v1/audio/speech".into()),
            },
            AudioProviderConfig::Kokoro {
                variant: Some("model-quantized".into()),
            },
        ];
        let kinds = configs.map(|config| config.provider_kind());
        assert_eq!(
            kinds,
            [
                AudioProviderKind::GeminiTts,
                AudioProviderKind::Elevenlabs,
                AudioProviderKind::FishTts,
                AudioProviderKind::FishSpeech,
                AudioProviderKind::OpenAiTts,
                AudioProviderKind::Kokoro,
            ]
        );
    }

    #[test]
    fn labels_and_voice_names_past_256_bytes_are_kept() {
        let mut long = provider(AudioProviderConfig::Elevenlabs);
        long.label = "l".repeat(600);
        assert_eq!(long.validate(), Ok(()));
        let voice = UserVoice {
            id: VoiceProfileId::new(),
            provider_id: long.id,
            name: "n".repeat(600),
            model_id: "model".into(),
            voice_id: "voice".into(),
            prompt: None,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        assert_eq!(voice.validate(), Ok(()));
    }

    #[test]
    fn local_provider_rejects_secret_reference() {
        assert!(matches!(
            provider(AudioProviderConfig::Kokoro { variant: None }).validate(),
            Err(TtsConfigurationError::InvalidData { .. })
        ));
    }

    #[test]
    fn synthesis_request_validates_retention_and_credentials() {
        let mut request = SynthesisRequest {
            id: RequestId::new(),
            provider: provider(AudioProviderConfig::OpenAiCompatible {
                base_url: None,
                request_path: None,
            }),
            model_id: "tts-1".into(),
            voice_id: "alloy".into(),
            prompt: None,
            text: "Read this message.".into(),
            output_asset_id: AssetId::new(),
            output_policy: TtsOutputPolicy::Preview {
                expires_at: TimestampMillis::new(2),
            },
            created_at: TimestampMillis::new(1),
        };
        assert_eq!(request.validate(), Ok(()));
        request.output_policy = TtsOutputPolicy::Preview {
            expires_at: request.created_at,
        };
        assert!(matches!(
            request.validate(),
            Err(TtsSynthesisValidationError::InvalidRequest { .. })
        ));
        request.output_policy = TtsOutputPolicy::Retained;
        request.provider.api_key_ref = None;
        assert!(matches!(
            request.validate(),
            Err(TtsSynthesisValidationError::InvalidRequest { .. })
        ));
    }
}
