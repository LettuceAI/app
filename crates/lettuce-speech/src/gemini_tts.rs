use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use lettuce_jobs::handle::CancellationToken;
use lettuce_network::{JsonAuth, JsonClient, JsonClientError, JsonSecretHeader, RequestPolicy};
use lettuce_settings::{HeaderName, SecretValue};
use serde::{Deserialize, Serialize};

use crate::{
    AudioProvider, AudioProviderConfig, AudioProviderVerificationError, AudioProviderVerifier,
    RuntimeSynthesis, SynthesisRequest, TtsRuntime, TtsRuntimeError,
};

#[derive(Debug, Clone)]
pub struct GeminiTtsRuntime {
    network: Arc<JsonClient>,
    endpoint_override: Option<String>,
}

impl GeminiTtsRuntime {
    #[must_use]
    pub fn new(network: Arc<JsonClient>) -> Self {
        Self {
            network,
            endpoint_override: None,
        }
    }

    #[cfg(test)]
    fn with_endpoint(network: Arc<JsonClient>, endpoint: String) -> Self {
        Self {
            network,
            endpoint_override: Some(endpoint),
        }
    }
}

#[derive(Serialize)]
struct GeminiRequest {
    contents: GeminiContents,
    generation_config: GeminiGenerationConfig,
}

#[derive(Serialize)]
struct GeminiContents {
    role: &'static str,
    parts: GeminiParts,
}

#[derive(Serialize)]
struct GeminiParts {
    text: String,
}

#[derive(Serialize)]
struct GeminiGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    response_modalities: Option<&'static [&'static str]>,
    speech_config: GeminiSpeechConfig,
}

#[derive(Serialize)]
struct GeminiSpeechConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    language_code: Option<&'static str>,
    voice_config: GeminiVoiceConfig,
}

#[derive(Serialize)]
struct GeminiVoiceConfig {
    prebuilt_voice_config: GeminiPrebuiltVoiceConfig,
}

#[derive(Serialize)]
struct GeminiPrebuiltVoiceConfig {
    voice_name: String,
}

#[derive(Deserialize)]
struct GeminiResponse {
    candidates: Vec<GeminiCandidate>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: GeminiContent,
}

#[derive(Deserialize)]
struct GeminiContent {
    parts: Vec<GeminiPart>,
}

#[derive(Deserialize)]
struct GeminiPart {
    #[serde(rename = "inlineData", alias = "inline_data")]
    inline_data: Option<GeminiInlineData>,
}

#[derive(Deserialize)]
struct GeminiInlineData {
    data: String,
    #[serde(rename = "mimeType", alias = "mime_type", default)]
    mime_type: Option<String>,
}

const GEMINI_PCM_SAMPLE_RATE: u32 = 24_000;
const GEMINI_PCM_CHANNELS: u16 = 1;
const PCM_BITS_PER_SAMPLE: u16 = 16;

/// Gemini TTS answers with a RIFF WAV file on newer models and with headerless
/// 16-bit little-endian PCM (`audio/L16;codec=pcm;rate=24000`, mono) on
/// others. PCM is wrapped in a WAV header with the rate and channel count its
/// MIME type names, 24 kHz mono by default.
pub(crate) fn gemini_wav(
    bytes: Vec<u8>,
    mime_type: Option<&str>,
) -> Result<Vec<u8>, TtsRuntimeError> {
    if bytes.starts_with(b"RIFF") {
        return Ok(bytes);
    }
    let mut sample_rate = GEMINI_PCM_SAMPLE_RATE;
    let mut channels = GEMINI_PCM_CHANNELS;
    for parameter in mime_type.unwrap_or_default().split(';').skip(1) {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "rate" => {
                sample_rate = value
                    .trim()
                    .parse()
                    .map_err(|_| TtsRuntimeError::Rejected {
                        reason: "wav sample rate parameter is not a number",
                    })?;
            }
            "channels" => {
                channels = value
                    .trim()
                    .parse()
                    .map_err(|_| TtsRuntimeError::Rejected {
                        reason: "wav channel count parameter is not a number",
                    })?;
            }
            _ => {}
        }
    }
    let block_align = channels
        .checked_mul(PCM_BITS_PER_SAMPLE / 8)
        .filter(|value| *value > 0)
        .ok_or(TtsRuntimeError::Rejected {
            reason: "wav block alignment is zero or overflows",
        })?;
    let byte_rate = sample_rate
        .checked_mul(u32::from(block_align))
        .filter(|value| *value > 0)
        .ok_or(TtsRuntimeError::Rejected {
            reason: "wav byte rate is zero or overflows",
        })?;
    let data_len = u32::try_from(bytes.len()).map_err(|_| TtsRuntimeError::Rejected {
        reason: "pcm data length exceeds the wav size range",
    })?;
    let riff_len = data_len.checked_add(36).ok_or(TtsRuntimeError::Rejected {
        reason: "wav riff length overflows",
    })?;
    let mut wav = Vec::with_capacity(bytes.len() + 44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&PCM_BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&bytes);
    Ok(wav)
}

#[async_trait]
impl AudioProviderVerifier for GeminiTtsRuntime {
    async fn verify_audio_provider(
        &self,
        provider: &AudioProvider,
        credential: Option<&SecretValue>,
    ) -> Result<bool, AudioProviderVerificationError> {
        provider.validate().map_err(|error| {
            tracing::warn!(%error, "provider configuration is invalid");
            AudioProviderVerificationError::InvalidInput {
                reason: "provider configuration is invalid",
            }
        })?;
        let AudioProviderConfig::Gemini {
            project_id,
            location,
        } = &provider.config
        else {
            return Err(AudioProviderVerificationError::InvalidInput {
                reason: "provider config is not the gemini kind",
            });
        };
        let project_id =
            project_id
                .as_deref()
                .ok_or(AudioProviderVerificationError::InvalidInput {
                    reason: "gemini provider has no project id",
                })?;
        if !valid_host_label(location) || !valid_path_segment(project_id) {
            return Err(AudioProviderVerificationError::InvalidInput {
                reason: "gemini location or project id is not valid",
            });
        }
        let credential = credential.ok_or(AudioProviderVerificationError::InvalidInput {
            reason: "api key is missing",
        })?;
        let auth = credential
            .with(|value| SecretValue::new(value.to_owned()))
            .map_err(|_| AudioProviderVerificationError::InvalidInput {
                reason: "api key is not a valid header value",
            })?;
        let project_header = SecretValue::new(project_id.to_owned()).map_err(|_| {
            AudioProviderVerificationError::InvalidInput {
                reason: "api key is not a valid header value",
            }
        })?;
        let endpoint = self
            .endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{location}-aiplatform.googleapis.com"));
        let path =
            format!("/v1beta1/projects/{project_id}/locations/{location}/publishers/google/models");
        let response = self
            .network
            .get_json(
                &endpoint,
                &path,
                &[],
                JsonAuth::Bearer(auth),
                vec![JsonSecretHeader {
                    name: HeaderName::new("x-goog-user-project").map_err(|_| {
                        AudioProviderVerificationError::InvalidInput {
                            reason: "auth header name is invalid",
                        }
                    })?,
                    value: project_header,
                }],
                RequestPolicy::PROBE,
            )
            .await
            .map_err(map_verification_network)?;
        Ok((200..300).contains(&response.status))
    }
}

pub(crate) struct GeminiGenerateContentParams<'a> {
    pub endpoint: &'a str,
    pub path: &'a str,
    pub auth: JsonAuth,
    pub extra_headers: Vec<JsonSecretHeader>,
    pub text: String,
    pub voice_name: String,
    pub include_response_modalities: bool,
    pub language_code: Option<&'static str>,
}

pub(crate) async fn synthesize_gemini_generate_content(
    network: &JsonClient,
    params: GeminiGenerateContentParams<'_>,
    cancellation: &CancellationToken,
) -> Result<RuntimeSynthesis, TtsRuntimeError> {
    let body = serde_json::to_vec(&GeminiRequest {
        contents: GeminiContents {
            role: "user",
            parts: GeminiParts { text: params.text },
        },
        generation_config: GeminiGenerationConfig {
            response_modalities: params.include_response_modalities.then_some(&["AUDIO"]),
            speech_config: GeminiSpeechConfig {
                language_code: params.language_code,
                voice_config: GeminiVoiceConfig {
                    prebuilt_voice_config: GeminiPrebuiltVoiceConfig {
                        voice_name: params.voice_name,
                    },
                },
            },
        },
    })
    .map_err(|error| {
        tracing::warn!(%error, "request body could not be serialized");
        TtsRuntimeError::Rejected {
            reason: "request body could not be serialized",
        }
    })?;
    if cancellation.is_cancelled() {
        return Err(TtsRuntimeError::Cancelled);
    }
    let response = tokio::select! {
        response = network.post_json(
            params.endpoint,
            params.path,
            body,
            &[],
            params.auth,
            params.extra_headers,
            RequestPolicy::GENERATION,
        ) => response.map_err(map_network)?,
        () = cancellation.cancelled() => return Err(TtsRuntimeError::Cancelled),
    };
    if !(200..300).contains(&response.status) {
        return Err(match response.status {
            401 | 403 => TtsRuntimeError::Unauthorized {
                reason: "provider rejected credentials",
            },
            408 | 429 | 500..=599 => TtsRuntimeError::ProviderUnavailable {
                status: response.status,
            },
            _ => TtsRuntimeError::Rejected {
                reason: "provider returned a non-retryable http status",
            },
        });
    }
    let response: GeminiResponse = serde_json::from_slice(&response.body).map_err(|error| {
        tracing::warn!(%error, "provider response is not valid json");
        TtsRuntimeError::Rejected {
            reason: "provider response is not valid json",
        }
    })?;
    let inline = response
        .candidates
        .iter()
        .flat_map(|candidate| &candidate.content.parts)
        .find_map(|part| part.inline_data.as_ref())
        .ok_or(TtsRuntimeError::Rejected {
            reason: "gemini response has no inline audio data",
        })?;
    let bytes = STANDARD.decode(&inline.data).map_err(|error| {
        tracing::warn!(%error, "audio payload is not valid base64");
        TtsRuntimeError::Rejected {
            reason: "audio payload is not valid base64",
        }
    })?;
    if bytes.is_empty() || bytes.len() > crate::MAX_TTS_RESPONSE_BYTES {
        return Err(TtsRuntimeError::Failed {
            reason: "gemini returned empty or oversized audio",
        });
    }
    let mime = inline.mime_type.as_deref();
    let lower = mime.unwrap_or_default().to_ascii_lowercase();
    if bytes.starts_with(b"RIFF")
        || lower.is_empty()
        || lower.starts_with("audio/l16")
        || lower.starts_with("audio/pcm")
    {
        return Ok(RuntimeSynthesis {
            bytes: gemini_wav(bytes, mime)?,
            declared_mime_type: "audio/wav".into(),
        });
    }
    let declared_mime_type = mime
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| value.starts_with("audio/"))
        .unwrap_or("audio/wav")
        .to_owned();
    Ok(RuntimeSynthesis {
        bytes,
        declared_mime_type,
    })
}

#[async_trait]
impl TtsRuntime for GeminiTtsRuntime {
    async fn synthesize(
        &self,
        request: &SynthesisRequest,
        credential: Option<&SecretValue>,
        cancellation: &CancellationToken,
    ) -> Result<RuntimeSynthesis, TtsRuntimeError> {
        request.validate().map_err(|error| {
            tracing::warn!(%error, "request failed validation");
            TtsRuntimeError::Rejected {
                reason: "request failed validation",
            }
        })?;
        let AudioProviderConfig::Gemini {
            project_id,
            location,
        } = &request.provider.config
        else {
            return Err(TtsRuntimeError::Rejected {
                reason: "request provider config is not the gemini kind",
            });
        };
        let project_id = project_id.as_deref().ok_or(TtsRuntimeError::Rejected {
            reason: "gemini provider has no project id",
        })?;
        if !valid_host_label(location)
            || !valid_path_segment(project_id)
            || !valid_path_segment(&request.model_id)
        {
            return Err(TtsRuntimeError::Rejected {
                reason: "gemini location, project id or model id is not valid",
            });
        }
        let credential = credential.ok_or(TtsRuntimeError::Rejected {
            reason: "api key is missing",
        })?;
        let auth = credential
            .with(|value| SecretValue::new(value.to_owned()))
            .map_err(|_| TtsRuntimeError::Rejected {
                reason: "api key is not a valid header value",
            })?;
        let project_header =
            SecretValue::new(project_id.to_owned()).map_err(|_| TtsRuntimeError::Rejected {
                reason: "project id cannot be held as a secret value",
            })?;
        let full_text = match request.prompt.as_deref() {
            Some(prompt) if !prompt.is_empty() => format!("{prompt}: {}", request.text),
            _ => request.text.clone(),
        };
        let endpoint = self
            .endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{location}-aiplatform.googleapis.com"));
        let path = format!(
            "/v1beta1/projects/{project_id}/locations/{location}/publishers/google/models/{}:generateContent",
            request.model_id
        );
        synthesize_gemini_generate_content(
            &self.network,
            GeminiGenerateContentParams {
                endpoint: &endpoint,
                path: &path,
                auth: JsonAuth::Bearer(auth),
                extra_headers: vec![JsonSecretHeader {
                    name: HeaderName::new("x-goog-user-project").map_err(|_| {
                        TtsRuntimeError::Rejected {
                            reason: "auth header name is invalid",
                        }
                    })?,
                    value: project_header,
                }],
                text: full_text,
                voice_name: resolve_voice_name(&request.voice_id),
                include_response_modalities: false,
                language_code: Some("en-us"),
            },
            cancellation,
        )
        .await
    }
}

fn resolve_voice_name(voice_id: &str) -> String {
    if voice_id.eq_ignore_ascii_case("preview") {
        "kore".into()
    } else {
        voice_id.to_lowercase()
    }
}

fn valid_host_label(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn valid_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn map_network(error: JsonClientError) -> TtsRuntimeError {
    match error {
        JsonClientError::InvalidUrl { .. }
        | JsonClientError::InvalidRequest { .. }
        | JsonClientError::RequestTooLarge
        | JsonClientError::ResponseTooLarge => TtsRuntimeError::Rejected {
            reason: "request url, body or response size was rejected by the http client",
        },
        JsonClientError::Transport { reason } => TtsRuntimeError::NetworkUnavailable { reason },
        JsonClientError::ClientConfiguration { reason } => TtsRuntimeError::Unavailable { reason },
    }
}

fn map_verification_network(error: JsonClientError) -> AudioProviderVerificationError {
    match error {
        JsonClientError::InvalidUrl { .. }
        | JsonClientError::InvalidRequest { .. }
        | JsonClientError::RequestTooLarge
        | JsonClientError::ResponseTooLarge => AudioProviderVerificationError::InvalidInput {
            reason: "request url, body or response size was rejected by the http client",
        },
        JsonClientError::Transport { reason } | JsonClientError::ClientConfiguration { reason } => {
            AudioProviderVerificationError::Unavailable { reason }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use lettuce_settings::{SecretOwnerId, SecretRef};
    use lettuce_types::{AssetId, AudioProviderId, RequestId, Revision, TimestampMillis};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use crate::{AudioProvider, TtsOutputPolicy};

    use super::*;

    async fn server(status: &'static str, body: Vec<u8>) -> (String, Arc<Mutex<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let request = captured.clone();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.expect("read");
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
                let Some(header_end) = bytes.windows(4).position(|value| value == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                    })
                    .unwrap_or(0);
                if bytes.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            *request.lock().expect("captured request") = bytes;
            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream
                .write_all(headers.as_bytes())
                .await
                .expect("write headers");
            stream.write_all(&body).await.expect("write body");
        });
        (format!("http://{address}"), captured)
    }

    fn request(project_id: &str) -> SynthesisRequest {
        SynthesisRequest {
            id: RequestId::new(),
            provider: AudioProvider {
                id: AudioProviderId::new(),
                secret_owner_id: SecretOwnerId::new(),
                label: "Gemini speech".into(),
                api_key_ref: Some(SecretRef::new()),
                config: AudioProviderConfig::Gemini {
                    project_id: Some(project_id.into()),
                    location: "us-central1".into(),
                },
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            model_id: "gemini-2.5-flash-tts".into(),
            voice_id: "Preview".into(),
            prompt: Some("Speak warmly".into()),
            text: "Keep authored spacing.".into(),
            output_asset_id: AssetId::new(),
            output_policy: TtsOutputPolicy::Retained,
            created_at: TimestampMillis::new(1),
        }
    }

    #[tokio::test]
    async fn sends_legacy_vertex_request_and_decodes_audio() {
        let body = serde_json::to_vec(&serde_json::json!({
            "candidates": [{"content": {"parts": [
                {"text": "metadata"},
                {"inlineData": {"data": "UklGRmF1ZGlv"}}
            ]}}]
        }))
        .expect("response JSON");
        let (endpoint, captured) = server("200 OK", body).await;
        let runtime = GeminiTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let result = runtime
            .synthesize(
                &request("project-canary"),
                Some(&SecretValue::new("access-token-canary").expect("secret")),
                &CancellationToken::new(),
            )
            .await
            .expect("synthesis");
        assert_eq!(result.bytes, b"RIFFaudio");
        assert_eq!(result.declared_mime_type, "audio/wav");
        let captured = captured.lock().expect("captured request");
        let split = captured
            .windows(4)
            .position(|value| value == b"\r\n\r\n")
            .expect("request headers");
        let headers = String::from_utf8_lossy(&captured[..split]);
        assert!(headers.starts_with(
            "POST /v1beta1/projects/project-canary/locations/us-central1/publishers/google/models/gemini-2.5-flash-tts:generateContent HTTP/1.1"
        ));
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains("authorization: bearer access-token-canary"));
        assert!(headers.contains("x-goog-user-project: project-canary"));
        let value: serde_json::Value =
            serde_json::from_slice(&captured[split + 4..]).expect("request JSON");
        assert_eq!(value["contents"]["role"], "user");
        assert_eq!(
            value["contents"]["parts"]["text"],
            "Speak warmly: Keep authored spacing."
        );
        assert_eq!(
            value["generation_config"]["speech_config"]["language_code"],
            "en-us"
        );
        assert_eq!(
            value["generation_config"]["speech_config"]["voice_config"]["prebuilt_voice_config"]["voice_name"],
            "kore"
        );
    }

    #[test]
    fn headerless_pcm_is_wrapped_in_a_wav_header_and_wav_passes_through() {
        let pcm = vec![1_u8, 0, 2, 0];
        let wav = gemini_wav(pcm.clone(), Some("audio/L16;codec=pcm;rate=24000")).expect("wav");
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().expect("len")), 40);
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        assert_eq!(
            u32::from_le_bytes(wav[24..28].try_into().expect("rate")),
            24_000
        );
        assert_eq!(
            u32::from_le_bytes(wav[28..32].try_into().expect("byte rate")),
            48_000
        );
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(&wav[44..], pcm.as_slice());
        let stereo =
            gemini_wav(pcm.clone(), Some("audio/pcm; rate=16000; channels=2")).expect("stereo wav");
        assert_eq!(u16::from_le_bytes([stereo[22], stereo[23]]), 2);
        assert_eq!(
            u32::from_le_bytes(stereo[24..28].try_into().expect("rate")),
            16_000
        );
        assert_eq!(
            gemini_wav(pcm.clone(), None).expect("default")[24..28],
            24_000_u32.to_le_bytes()
        );
        assert_eq!(
            gemini_wav(b"RIFFaudio".to_vec(), Some("audio/wav")).expect("wav"),
            b"RIFFaudio"
        );
    }

    #[tokio::test]
    async fn rejects_unsafe_routing_and_preflight_cancellation() {
        let runtime = GeminiTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            "http://127.0.0.1:1".into(),
        );
        let credential = SecretValue::new("secret").expect("secret");
        assert!(matches!(
            runtime
                .synthesize(
                    &request("../project"),
                    Some(&credential),
                    &CancellationToken::new(),
                )
                .await,
            Err(TtsRuntimeError::Rejected { .. })
        ));
        let (endpoint, _) = server("400 Bad Request", b"{}".to_vec()).await;
        let runtime = GeminiTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        assert!(matches!(
            runtime
                .synthesize(
                    &request("project"),
                    Some(&credential),
                    &CancellationToken::new(),
                )
                .await,
            Err(TtsRuntimeError::Rejected { .. })
        ));
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(matches!(
            runtime
                .synthesize(&request("project"), Some(&credential), &cancellation)
                .await,
            Err(TtsRuntimeError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn verifies_credentials_in_the_configured_location() {
        let (endpoint, captured) = server("200 OK", b"{}".to_vec()).await;
        let runtime = GeminiTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let mut provider = request("project-canary").provider;
        provider.config = AudioProviderConfig::Gemini {
            project_id: Some("project-canary".into()),
            location: "europe-west4".into(),
        };
        assert!(
            runtime
                .verify_audio_provider(
                    &provider,
                    Some(&SecretValue::new("access-token-canary").expect("secret")),
                )
                .await
                .expect("verification")
        );
        {
            let captured = captured.lock().expect("captured request");
            let headers = String::from_utf8_lossy(&captured);
            assert!(headers.starts_with(
                "GET /v1beta1/projects/project-canary/locations/europe-west4/publishers/google/models HTTP/1.1"
            ));
            let headers = headers.to_ascii_lowercase();
            assert!(headers.contains("authorization: bearer access-token-canary"));
            assert!(headers.contains("x-goog-user-project: project-canary"));
        }

        let (endpoint, _) = server("403 Forbidden", b"{}".to_vec()).await;
        let runtime = GeminiTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        assert!(
            !runtime
                .verify_audio_provider(
                    &provider,
                    Some(&SecretValue::new("rejected").expect("secret")),
                )
                .await
                .expect("rejected verification")
        );
    }
}
