use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use lettuce_jobs::handle::CancellationToken;
use lettuce_network::{JsonAuth, JsonClient, JsonClientError, JsonQueryParameter, RequestPolicy};
use lettuce_settings::{HeaderName, SecretValue};
use serde::{Deserialize, Serialize};

use crate::{
    AudioProvider, AudioProviderConfig, AudioProviderVerificationError, AudioProviderVerifier,
    CreatedVoice, DiscoveredVoiceDraft, RuntimeSynthesis, RuntimeVoiceDesignPreview,
    SynthesisRequest, TtsRuntime, TtsRuntimeError, VoiceCreationRequest, VoiceDesignRequest,
    VoiceDesignRuntime, VoiceDesignRuntimeError, VoiceDiscovery, VoiceDiscoveryError,
};

const OUTPUT_FORMAT: &str = "mp3_44100_128";
const MAX_VOICE_PAGES: usize = 100;

#[derive(Debug, Clone)]
pub struct ElevenLabsTtsRuntime {
    network: Arc<JsonClient>,
    endpoint_override: Option<String>,
}

impl ElevenLabsTtsRuntime {
    #[must_use]
    pub fn new(network: Arc<JsonClient>) -> Self {
        Self {
            network,
            endpoint_override: None,
        }
    }

    fn endpoint(&self, provider: &AudioProvider) -> String {
        self.endpoint_override
            .clone()
            .or_else(|| provider.config.endpoint())
            .unwrap_or_default()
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
struct ElevenLabsRequest<'a> {
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_id: Option<&'a str>,
}

#[derive(Serialize)]
struct ElevenLabsVoiceDesignRequest<'a> {
    text: &'a str,
    voice_description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loudness: Option<f64>,
}

#[derive(Deserialize)]
struct ElevenLabsVoiceDesignResponse {
    previews: Vec<ElevenLabsVoiceDesignPreview>,
}

#[derive(Deserialize)]
struct ElevenLabsVoiceDesignPreview {
    generated_voice_id: String,
    audio_base_64: String,
    duration_secs: f64,
    media_type: String,
}

#[derive(Serialize)]
struct ElevenLabsVoiceCreationRequest<'a> {
    voice_name: &'a str,
    generated_voice_id: &'a str,
    voice_description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct ElevenLabsVoiceCreationResponse {
    voice_id: String,
}

#[derive(Deserialize)]
struct ElevenLabsVoicesResponse {
    voices: Vec<serde_json::Value>,
    #[serde(default)]
    has_more: bool,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct ElevenLabsErrorResponse {
    detail: ElevenLabsErrorDetail,
}

#[derive(Deserialize)]
struct ElevenLabsErrorDetail {
    code: Option<String>,
    status: Option<String>,
}

fn lacks_only_permission(body: &[u8]) -> bool {
    serde_json::from_slice::<ElevenLabsErrorResponse>(body).is_ok_and(|error| {
        [error.detail.code, error.detail.status]
            .into_iter()
            .flatten()
            .any(|code| {
                matches!(
                    code.as_str(),
                    "insufficient_permissions" | "missing_permissions"
                )
            })
    })
}

#[derive(Deserialize)]
struct ElevenLabsVoice {
    voice_id: String,
    name: String,
    preview_url: Option<String>,
    labels: Option<BTreeMap<String, Option<String>>>,
    category: Option<String>,
    description: Option<String>,
}

impl ElevenLabsVoice {
    fn into_draft(self) -> DiscoveredVoiceDraft {
        let mut labels: BTreeMap<String, String> = self
            .labels
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?)))
            .filter(|(key, _)| !key.is_empty())
            .collect();
        if let Some(category) = self.category {
            labels.insert("category".into(), category);
        }
        if let Some(description) = self.description {
            labels.insert("description".into(), description);
        }
        DiscoveredVoiceDraft {
            voice_id: self.voice_id,
            name: self.name,
            preview_url: self.preview_url.filter(|url| !url.trim().is_empty()),
            labels,
        }
    }
}

#[async_trait]
impl AudioProviderVerifier for ElevenLabsTtsRuntime {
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
        if !matches!(&provider.config, AudioProviderConfig::Elevenlabs) {
            return Err(AudioProviderVerificationError::InvalidInput {
                reason: "provider config is not the expected kind",
            });
        }
        let credential = credential.ok_or(AudioProviderVerificationError::InvalidInput {
            reason: "api key is missing",
        })?;
        let auth = JsonAuth::Header {
            name: HeaderName::new("xi-api-key").map_err(|_| {
                AudioProviderVerificationError::InvalidInput {
                    reason: "auth header name is invalid",
                }
            })?,
            value: credential
                .with(|value| SecretValue::new(value.to_owned()))
                .map_err(|_| AudioProviderVerificationError::InvalidInput {
                    reason: "api key is not a valid header value",
                })?,
        };
        let response = self
            .network
            .get_json_with_query(
                &self.endpoint(provider),
                "/v2/voices",
                &[
                    JsonQueryParameter {
                        name: "page_size",
                        value: "1",
                    },
                    JsonQueryParameter {
                        name: "include_total_count",
                        value: "false",
                    },
                ],
                &[],
                auth,
                Vec::new(),
                RequestPolicy::PROBE,
            )
            .await
            .map_err(map_verification_network)?;
        Ok((200..300).contains(&response.status) || lacks_only_permission(&response.body))
    }
}

impl ElevenLabsTtsRuntime {
    async fn fetch_voices(
        &self,
        provider: &AudioProvider,
        credential: &SecretValue,
        search: Option<&str>,
    ) -> Result<Vec<DiscoveredVoiceDraft>, VoiceDiscoveryError> {
        provider.validate().map_err(|error| {
            tracing::warn!(%error, "provider configuration is invalid");
            VoiceDiscoveryError::InvalidData {
                reason: "provider configuration is invalid",
            }
        })?;
        if !matches!(&provider.config, AudioProviderConfig::Elevenlabs) {
            return Err(VoiceDiscoveryError::InvalidData {
                reason: "provider config is not the expected kind",
            });
        }
        let mut ids = HashSet::new();
        let mut voices = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..MAX_VOICE_PAGES {
            let page = self
                .fetch_voice_page(provider, credential, search, page_token.as_deref())
                .await?;
            for voice in page.voices {
                let draft = match serde_json::from_value::<ElevenLabsVoice>(voice) {
                    Ok(voice) => voice.into_draft(),
                    Err(error) => {
                        tracing::warn!(%error, "skipping a voice that could not be read");
                        continue;
                    }
                };
                if let Err(error) = draft.validate() {
                    tracing::warn!(%error, "skipping a voice that is not usable");
                    continue;
                }
                if ids.insert(draft.voice_id.clone()) {
                    voices.push(draft);
                }
            }
            let next = page.next_page_token.filter(|token| !token.is_empty());
            if !page.has_more || next.is_none() || next == page_token {
                return Ok(voices);
            }
            page_token = next;
        }
        tracing::warn!("the voice list was cut off at the page limit");
        Ok(voices)
    }

    async fn fetch_voice_page(
        &self,
        provider: &AudioProvider,
        credential: &SecretValue,
        search: Option<&str>,
        page_token: Option<&str>,
    ) -> Result<ElevenLabsVoicesResponse, VoiceDiscoveryError> {
        let auth = JsonAuth::Header {
            name: HeaderName::new("xi-api-key").map_err(|_| VoiceDiscoveryError::InvalidData {
                reason: "auth header name is invalid",
            })?,
            value: credential
                .with(|value| SecretValue::new(value.to_owned()))
                .map_err(|_| VoiceDiscoveryError::InvalidData {
                    reason: "api key is not a valid header value",
                })?,
        };
        let mut query = vec![
            JsonQueryParameter {
                name: "page_size",
                value: "100",
            },
            JsonQueryParameter {
                name: "include_total_count",
                value: "false",
            },
        ];
        if let Some(value) = search {
            query.push(JsonQueryParameter {
                name: "search",
                value,
            });
        }
        if let Some(value) = page_token {
            query.push(JsonQueryParameter {
                name: "next_page_token",
                value,
            });
        }
        let response = self
            .network
            .get_json_with_query(
                &self.endpoint(provider),
                "/v2/voices",
                &query,
                &[],
                auth,
                Vec::new(),
                RequestPolicy::BROWSE,
            )
            .await
            .map_err(map_discovery_network)?;
        if !(200..300).contains(&response.status) {
            return Err(match response.status {
                408 | 429 | 500..=599 => VoiceDiscoveryError::Unavailable {
                    reason: "provider returned a transient http status",
                },
                _ => VoiceDiscoveryError::InvalidData {
                    reason: "provider returned a non-retryable http status",
                },
            });
        }
        serde_json::from_slice(&response.body).map_err(|error| {
            tracing::warn!(%error, "provider response is not valid json");
            VoiceDiscoveryError::InvalidData {
                reason: "provider response is not valid json",
            }
        })
    }
}

#[async_trait]
impl VoiceDiscovery for ElevenLabsTtsRuntime {
    async fn fetch_configured_voices(
        &self,
        provider: &AudioProvider,
        credential: &SecretValue,
    ) -> Result<Vec<DiscoveredVoiceDraft>, VoiceDiscoveryError> {
        self.fetch_voices(provider, credential, None).await
    }
}

#[async_trait]
impl crate::VoiceSearch for ElevenLabsTtsRuntime {
    async fn search_voices(
        &self,
        provider: &AudioProvider,
        credential: &SecretValue,
        search: &str,
    ) -> Result<Vec<DiscoveredVoiceDraft>, VoiceDiscoveryError> {
        self.fetch_voices(provider, credential, Some(search)).await
    }
}

#[async_trait]
impl TtsRuntime for ElevenLabsTtsRuntime {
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
        if !matches!(&request.provider.config, AudioProviderConfig::Elevenlabs)
            || !valid_path_segment(&request.voice_id)
        {
            return Err(TtsRuntimeError::Rejected {
                reason: "request provider is not elevenlabs or the voice id is not a valid path segment",
            });
        }
        let credential = credential.ok_or(TtsRuntimeError::Rejected {
            reason: "api key is missing",
        })?;
        let auth = JsonAuth::Header {
            name: HeaderName::new("xi-api-key").map_err(|_| TtsRuntimeError::Rejected {
                reason: "auth header name is invalid",
            })?,
            value: credential
                .with(|value| SecretValue::new(value.to_owned()))
                .map_err(|_| TtsRuntimeError::Rejected {
                    reason: "api key is not a valid header value",
                })?,
        };
        let body = serde_json::to_vec(&ElevenLabsRequest {
            text: &request.text,
            model_id: (!crate::tts_models::is_voice_design_model(&request.model_id))
                .then_some(request.model_id.as_str()),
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
        let path = format!("/v1/text-to-speech/{}", request.voice_id);
        let endpoint = self.endpoint(&request.provider);
        let response = tokio::select! {
            response = self.network.post_json_with_query(
                &endpoint,
                &path,
                &[JsonQueryParameter { name: "output_format", value: OUTPUT_FORMAT }],
                body,
                &[],
                auth,
                Vec::new(),
                RequestPolicy::GENERATION,
            ) => response.map_err(map_network)?,
            () = cancellation.cancelled() => return Err(TtsRuntimeError::Cancelled),
        };
        if !(200..300).contains(&response.status) {
            return Err(match response.status {
                408 | 429 | 500..=599 => TtsRuntimeError::ProviderUnavailable {
                    status: response.status,
                },
                401 => TtsRuntimeError::Unauthorized {
                    reason: "provider rejected credentials",
                },
                _ => TtsRuntimeError::ProviderRejected {
                    status: response.status,
                },
            });
        }
        Ok(RuntimeSynthesis {
            bytes: response.body,
            declared_mime_type: "audio/mpeg".into(),
        })
    }
}

#[async_trait]
impl VoiceDesignRuntime for ElevenLabsTtsRuntime {
    async fn design_voice(
        &self,
        request: &VoiceDesignRequest,
        credential: &SecretValue,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RuntimeVoiceDesignPreview>, VoiceDesignRuntimeError> {
        request.validate().map_err(|error| {
            tracing::warn!(%error, "request failed validation");
            VoiceDesignRuntimeError::Rejected {
                reason: "request failed validation",
            }
        })?;
        let auth = JsonAuth::Header {
            name: HeaderName::new("xi-api-key").map_err(|_| VoiceDesignRuntimeError::Rejected {
                reason: "auth header name is invalid",
            })?,
            value: credential
                .with(|value| SecretValue::new(value.to_owned()))
                .map_err(|_| VoiceDesignRuntimeError::Rejected {
                    reason: "api key is not a valid header value",
                })?,
        };
        let body = serde_json::to_vec(&ElevenLabsVoiceDesignRequest {
            text: &request.text_sample,
            voice_description: &request.voice_description,
            model_id: request.model_id.as_deref(),
            loudness: None,
        })
        .map_err(|error| {
            tracing::warn!(%error, "request body could not be serialized");
            VoiceDesignRuntimeError::Rejected {
                reason: "request body could not be serialized",
            }
        })?;
        if cancellation.is_cancelled() {
            return Err(VoiceDesignRuntimeError::Cancelled);
        }
        let endpoint = self.endpoint(&request.provider);
        let response = tokio::select! {
            response = self.network.post_json(
                &endpoint,
                "/v1/text-to-voice/design",
                body,
                &[],
                auth,
                Vec::new(),
                RequestPolicy::GENERATION,
            ) => response.map_err(map_voice_design_network)?,
            () = cancellation.cancelled() => return Err(VoiceDesignRuntimeError::Cancelled),
        };
        if !(200..300).contains(&response.status) {
            return Err(match response.status {
                408 | 429 | 500..=599 => VoiceDesignRuntimeError::Unavailable {
                    reason: "provider returned a transient http status",
                },
                _ => VoiceDesignRuntimeError::Rejected {
                    reason: "provider returned a non-retryable http status",
                },
            });
        }
        if cancellation.is_cancelled() {
            return Err(VoiceDesignRuntimeError::Cancelled);
        }
        let response: ElevenLabsVoiceDesignResponse = serde_json::from_slice(&response.body)
            .map_err(|error| {
                tracing::warn!(%error, "provider response is not valid json");
                VoiceDesignRuntimeError::Rejected {
                    reason: "provider response is not valid json",
                }
            })?;
        if response.previews.is_empty() {
            return Err(VoiceDesignRuntimeError::Rejected {
                reason: "preview list is empty",
            });
        }
        response
            .previews
            .into_iter()
            .take(
                request
                    .num_previews
                    .map_or(usize::MAX, |count| count as usize),
            )
            .map(|preview| {
                let output = RuntimeVoiceDesignPreview {
                    generated_voice_id: preview.generated_voice_id,
                    bytes: STANDARD.decode(preview.audio_base_64).map_err(|error| {
                        tracing::warn!(%error, "audio payload is not valid base64");
                        VoiceDesignRuntimeError::Rejected {
                            reason: "audio payload is not valid base64",
                        }
                    })?,
                    duration_secs: preview.duration_secs,
                    declared_mime_type: preview.media_type,
                };
                output.validate().map_err(|error| {
                    tracing::warn!(%error, "output failed validation");
                    VoiceDesignRuntimeError::Rejected {
                        reason: "output failed validation",
                    }
                })?;
                Ok(output)
            })
            .collect()
    }

    async fn create_voice(
        &self,
        request: &VoiceCreationRequest,
        credential: &SecretValue,
        cancellation: &CancellationToken,
    ) -> Result<CreatedVoice, VoiceDesignRuntimeError> {
        request.validate().map_err(|error| {
            tracing::warn!(%error, "request failed validation");
            VoiceDesignRuntimeError::Rejected {
                reason: "request failed validation",
            }
        })?;
        let auth = JsonAuth::Header {
            name: HeaderName::new("xi-api-key").map_err(|_| VoiceDesignRuntimeError::Rejected {
                reason: "auth header name is invalid",
            })?,
            value: credential
                .with(|value| SecretValue::new(value.to_owned()))
                .map_err(|_| VoiceDesignRuntimeError::Rejected {
                    reason: "api key is not a valid header value",
                })?,
        };
        let body = serde_json::to_vec(&ElevenLabsVoiceCreationRequest {
            voice_name: &request.voice_name,
            generated_voice_id: &request.generated_voice_id,
            voice_description: &request.voice_description,
            labels: None,
        })
        .map_err(|error| {
            tracing::warn!(%error, "request body could not be serialized");
            VoiceDesignRuntimeError::Rejected {
                reason: "request body could not be serialized",
            }
        })?;
        if cancellation.is_cancelled() {
            return Err(VoiceDesignRuntimeError::Cancelled);
        }
        let endpoint = self.endpoint(&request.provider);
        let response = tokio::select! {
            response = self.network.post_json(
                &endpoint,
                "/v1/text-to-voice",
                body,
                &[],
                auth,
                Vec::new(),
                RequestPolicy::GENERATION_ONCE,
            ) => response.map_err(|error| match error {
                JsonClientError::Transport { .. } | JsonClientError::ResponseTooLarge => VoiceDesignRuntimeError::OutcomeUnknown { reason: "transport failed or the response was too large after the request was sent" },
                JsonClientError::ClientConfiguration { .. } => VoiceDesignRuntimeError::Unavailable { reason: "http client configuration failed" },
                _ => VoiceDesignRuntimeError::Rejected { reason: "http client rejected the request" },
            })?,
            () = cancellation.cancelled() => return Err(VoiceDesignRuntimeError::Cancelled),
        };
        if !(200..300).contains(&response.status) {
            return Err(VoiceDesignRuntimeError::ProviderRejected {
                status: response.status,
            });
        }
        let response: ElevenLabsVoiceCreationResponse = serde_json::from_slice(&response.body)
            .map_err(|error| {
                tracing::warn!(%error, "provider response is not valid json");
                VoiceDesignRuntimeError::OutcomeUnknown {
                    reason: "provider response is not valid json",
                }
            })?;
        let created = CreatedVoice {
            voice_id: response.voice_id,
        };
        created.validate().map_err(|error| {
            tracing::warn!(%error, "created voice failed validation");
            VoiceDesignRuntimeError::OutcomeUnknown {
                reason: "created voice failed validation",
            }
        })?;
        Ok(created)
    }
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

fn map_voice_design_network(error: JsonClientError) -> VoiceDesignRuntimeError {
    match error {
        JsonClientError::InvalidUrl { .. }
        | JsonClientError::InvalidRequest { .. }
        | JsonClientError::RequestTooLarge
        | JsonClientError::ResponseTooLarge => VoiceDesignRuntimeError::Rejected {
            reason: "request url, body or response size was rejected by the http client",
        },
        JsonClientError::Transport { reason } | JsonClientError::ClientConfiguration { reason } => {
            VoiceDesignRuntimeError::Unavailable { reason }
        }
    }
}

fn map_discovery_network(error: JsonClientError) -> VoiceDiscoveryError {
    match error {
        JsonClientError::InvalidUrl { .. }
        | JsonClientError::InvalidRequest { .. }
        | JsonClientError::RequestTooLarge
        | JsonClientError::ResponseTooLarge => VoiceDiscoveryError::InvalidData {
            reason: "request url, body or response size was rejected by the http client",
        },
        JsonClientError::Transport { reason } | JsonClientError::ClientConfiguration { reason } => {
            VoiceDiscoveryError::Unavailable { reason }
        }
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

    fn json_response(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    async fn voice_pages(pages: Vec<Vec<u8>>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = lines.clone();
        tokio::spawn(async move {
            for page in pages {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                while !bytes.windows(4).any(|value| value == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).await.expect("read");
                    assert!(read > 0);
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8_lossy(&bytes).into_owned();
                seen.lock()
                    .expect("request lines")
                    .push(request.lines().next().expect("request line").to_owned());
                stream.write_all(&page).await.expect("write response");
            }
        });
        (format!("http://{address}"), lines)
    }

    async fn server(response: Vec<u8>) -> (String, Arc<Mutex<Vec<u8>>>) {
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
            stream.write_all(&response).await.expect("write response");
        });
        (format!("http://{address}"), captured)
    }

    fn request(voice_id: &str) -> SynthesisRequest {
        SynthesisRequest {
            id: RequestId::new(),
            provider: AudioProvider {
                id: AudioProviderId::new(),
                secret_owner_id: SecretOwnerId::new(),
                label: "ElevenLabs speech".into(),
                api_key_ref: Some(SecretRef::new()),
                config: AudioProviderConfig::Elevenlabs,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            model_id: "eleven_multilingual_v2".into(),
            voice_id: voice_id.into(),
            prompt: Some("Ignored by this provider".into()),
            text: "Keep authored spacing.".into(),
            output_asset_id: AssetId::new(),
            output_policy: TtsOutputPolicy::Retained,
            created_at: TimestampMillis::new(1),
        }
    }

    fn design_request() -> VoiceDesignRequest {
        VoiceDesignRequest {
            id: RequestId::new(),
            provider: request("voice").provider,
            text_sample: "A".repeat(100),
            voice_description: "A warm and expressive narrator".into(),
            model_id: Some("eleven_ttv_v3".into()),
            num_previews: Some(1),
            expires_at: TimestampMillis::new(10_000),
            created_at: TimestampMillis::new(1),
        }
    }

    fn creation_request() -> VoiceCreationRequest {
        VoiceCreationRequest {
            provider: request("voice").provider,
            voice_name: "Storyteller".into(),
            generated_voice_id: "generated-1".into(),
            voice_description: "A warm and expressive narrator".into(),
        }
    }

    #[tokio::test]
    async fn sends_legacy_endpoint_auth_query_and_payload() {
        let (endpoint, captured) =
            server(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nID3audio".to_vec()).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let result = runtime
            .synthesize(
                &request("voice.canary-1"),
                Some(&SecretValue::new("api-key-canary").expect("secret")),
                &CancellationToken::new(),
            )
            .await
            .expect("synthesis");
        assert_eq!(result.bytes, b"ID3audio");
        assert_eq!(result.declared_mime_type, "audio/mpeg");
        let captured = captured.lock().expect("captured request");
        let split = captured
            .windows(4)
            .position(|value| value == b"\r\n\r\n")
            .expect("request headers");
        let headers = String::from_utf8_lossy(&captured[..split]);
        assert!(headers.starts_with(
            "POST /v1/text-to-speech/voice.canary-1?output_format=mp3_44100_128 HTTP/1.1"
        ));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("xi-api-key: api-key-canary")
        );
        let value: serde_json::Value =
            serde_json::from_slice(&captured[split + 4..]).expect("request JSON");
        assert_eq!(value["text"], "Keep authored spacing.");
        assert_eq!(value["model_id"], "eleven_multilingual_v2");
        assert_eq!(value.as_object().expect("object").len(), 2);
    }

    #[tokio::test]
    async fn rejects_unsafe_voice_path_before_transport() {
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            "http://127.0.0.1:1".into(),
        );
        assert!(matches!(
            runtime
                .synthesize(
                    &request("../voice"),
                    Some(&SecretValue::new("secret").expect("secret")),
                    &CancellationToken::new(),
                )
                .await,
            Err(TtsRuntimeError::Rejected { .. })
        ));
    }

    #[tokio::test]
    async fn designs_voice_with_legacy_payload_and_decodes_preview_audio() {
        let body = br#"{"previews":[{"generated_voice_id":"generated-1","audio_base_64":"SUQzYXVkaW8=","duration_secs":2.5,"media_type":"audio/mpeg"}]}"#;
        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect();
        let (endpoint, captured) = server(response).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let previews = runtime
            .design_voice(
                &design_request(),
                &SecretValue::new("voice-design-canary").expect("secret"),
                &CancellationToken::new(),
            )
            .await
            .expect("voice design");
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].generated_voice_id, "generated-1");
        assert_eq!(previews[0].bytes, b"ID3audio");
        assert_eq!(previews[0].duration_secs, 2.5);

        let captured = captured.lock().expect("captured request");
        let split = captured
            .windows(4)
            .position(|value| value == b"\r\n\r\n")
            .expect("request headers");
        let headers = String::from_utf8_lossy(&captured[..split]);
        assert!(headers.starts_with("POST /v1/text-to-voice/design HTTP/1.1"));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("xi-api-key: voice-design-canary")
        );
        let value: serde_json::Value =
            serde_json::from_slice(&captured[split + 4..]).expect("request JSON");
        assert_eq!(value["text"], "A".repeat(100));
        assert_eq!(value["voice_description"], "A warm and expressive narrator");
        assert_eq!(value["model_id"], "eleven_ttv_v3");
        assert!(value.get("num_previews").is_none());
        assert!(value.get("loudness").is_none());
    }

    #[tokio::test]
    async fn billable_voice_creation_sends_once_even_on_errors_drops_and_redirects() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for scenario in ["server_error", "drop", "redirect"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            let endpoint = format!("http://{}", listener.local_addr().expect("address"));
            let requests = Arc::new(AtomicUsize::new(0));
            let received = requests.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.expect("accept");
                    let mut buffer = [0_u8; 4096];
                    let read = stream.read(&mut buffer).await.expect("read request");
                    assert!(
                        read > 0,
                        "received request bytes before dropping or responding"
                    );
                    received.fetch_add(1, Ordering::SeqCst);
                    let response: &[u8] = match scenario {
                        "server_error" => b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        "redirect" => b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /v1/text-to-voice\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        _ => continue,
                    };
                    stream.write_all(response).await.expect("response");
                }
            });
            let runtime = ElevenLabsTtsRuntime::with_endpoint(
                Arc::new(JsonClient::new().expect("network client")),
                endpoint,
            );
            let outcome = runtime
                .create_voice(
                    &creation_request(),
                    &SecretValue::new("create-no-retry").expect("secret"),
                    &CancellationToken::new(),
                )
                .await;
            server.abort();
            let expected = match scenario {
                "server_error" => "ProviderRejected { status: 503 }",
                "redirect" => "ProviderRejected { status: 307 }",
                _ => "OutcomeUnknown",
            };
            assert!(format!("{:?}", outcome.expect_err("failure")).starts_with(expected));
            assert_eq!(
                requests.load(Ordering::SeqCst),
                1,
                "billable create must send once, scenario={scenario}"
            );
        }
    }

    #[tokio::test]
    async fn creates_voice_from_generated_preview_with_legacy_payload() {
        let body = br#"{"voice_id":"created-voice-1","name":"Storyteller"}"#;
        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect();
        let (endpoint, captured) = server(response).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let created = runtime
            .create_voice(
                &creation_request(),
                &SecretValue::new("voice-create-canary").expect("secret"),
                &CancellationToken::new(),
            )
            .await
            .expect("voice creation");
        assert_eq!(created.voice_id, "created-voice-1");

        let captured = captured.lock().expect("captured request");
        let split = captured
            .windows(4)
            .position(|value| value == b"\r\n\r\n")
            .expect("request headers");
        let headers = String::from_utf8_lossy(&captured[..split]);
        assert!(headers.starts_with("POST /v1/text-to-voice HTTP/1.1"));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("xi-api-key: voice-create-canary")
        );
        let value: serde_json::Value =
            serde_json::from_slice(&captured[split + 4..]).expect("request JSON");
        assert_eq!(value["voice_name"], "Storyteller");
        assert_eq!(value["generated_voice_id"], "generated-1");
        assert_eq!(value["voice_description"], "A warm and expressive narrator");
        assert!(value.get("labels").is_none());
    }

    #[tokio::test]
    async fn searches_the_voice_library_by_text() {
        let body =
            br#"{"voices":[{"voice_id":"voice-2","name":"Deep","labels":null}],"has_more":true}"#;
        let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let response = headers
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect();
        let (endpoint, captured) = server(response).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let voices = crate::VoiceSearch::search_voices(
            &runtime,
            &request("voice").provider,
            &SecretValue::new("api-key-canary").expect("secret"),
            "deep narrator",
        )
        .await
        .expect("voice search");
        assert_eq!(voices[0].voice_id, "voice-2");
        let captured = captured.lock().expect("captured request");
        assert!(String::from_utf8_lossy(&captured).starts_with(
            "GET /v2/voices?page_size=100&include_total_count=false&search=deep+narrator HTTP/1.1"
        ));
    }

    #[tokio::test]
    async fn discovers_configured_voices_and_merges_provider_metadata() {
        let body = br#"{"voices":[{"voice_id":"voice-1","name":"Narrator","preview_url":"https://audio.example/preview.mp3","labels":{"accent":"calm","category":"old"},"category":"professional","description":"Warm voice"}],"has_more":false}"#;
        let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let response = headers
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect();
        let (endpoint, captured) = server(response).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let voices = runtime
            .fetch_configured_voices(
                &request("voice").provider,
                &SecretValue::new("api-key-canary").expect("secret"),
            )
            .await
            .expect("voice discovery");
        assert_eq!(voices.len(), 1);
        assert_eq!(voices[0].voice_id, "voice-1");
        assert_eq!(voices[0].name, "Narrator");
        assert_eq!(voices[0].labels["accent"], "calm");
        assert_eq!(voices[0].labels["category"], "professional");
        assert_eq!(voices[0].labels["description"], "Warm voice");
        let captured = captured.lock().expect("captured request");
        let headers = String::from_utf8_lossy(&captured);
        assert!(
            headers.starts_with("GET /v2/voices?page_size=100&include_total_count=false HTTP/1.1")
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("xi-api-key: api-key-canary")
        );
    }

    #[tokio::test]
    async fn reads_every_voice_page_and_skips_only_unusable_voices() {
        let first = r#"{"voices":[{"voice_id":"a","name":"Ada","preview_url":"","labels":{"accent":null,"":"x","age":"young"}},{"voice_id":"b","name":""},{"voice_id":7}],"has_more":true,"next_page_token":"page two"}"#;
        let second = r#"{"voices":[{"voice_id":"a","name":"Ada again"},{"voice_id":"c","name":"Cole","labels":null}],"has_more":false,"next_page_token":null}"#;
        let (endpoint, lines) = voice_pages(vec![
            json_response("200 OK", first),
            json_response("200 OK", second),
        ])
        .await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let voices = runtime
            .fetch_configured_voices(
                &request("voice").provider,
                &SecretValue::new("api-key-canary").expect("secret"),
            )
            .await
            .expect("voice discovery");
        assert_eq!(
            voices
                .iter()
                .map(|voice| (voice.voice_id.as_str(), voice.name.as_str()))
                .collect::<Vec<_>>(),
            [("a", "Ada"), ("c", "Cole")]
        );
        assert_eq!(voices[0].preview_url, None);
        assert_eq!(
            voices[0].labels,
            BTreeMap::from([("age".to_owned(), "young".to_owned())])
        );
        assert_eq!(
            *lines.lock().expect("request lines"),
            [
                "GET /v2/voices?page_size=100&include_total_count=false HTTP/1.1",
                "GET /v2/voices?page_size=100&include_total_count=false&next_page_token=page+two HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn refused_speech_reports_the_reason() {
        for (status, expected) in [
            (
                "401 Unauthorized",
                TtsRuntimeError::Unauthorized {
                    reason: "provider rejected credentials",
                },
            ),
            (
                "402 Payment Required",
                TtsRuntimeError::ProviderRejected { status: 402 },
            ),
            (
                "404 Not Found",
                TtsRuntimeError::ProviderRejected { status: 404 },
            ),
        ] {
            let (endpoint, _) = server(json_response(status, "{}")).await;
            let runtime = ElevenLabsTtsRuntime::with_endpoint(
                Arc::new(JsonClient::new().expect("network client")),
                endpoint,
            );
            let error = runtime
                .synthesize(
                    &request("voice"),
                    Some(&SecretValue::new("api-key-canary").expect("secret")),
                    &CancellationToken::new(),
                )
                .await
                .err();
            assert_eq!(error, Some(expected), "{status}");
        }
    }

    #[tokio::test]
    async fn a_key_limited_to_speech_still_verifies() {
        for (body, valid) in [
            (r#"{"detail":{"code":"insufficient_permissions"}}"#, true),
            (r#"{"detail":{"status":"missing_permissions"}}"#, true),
            (r#"{"detail":{"code":"invalid_api_key"}}"#, false),
        ] {
            let (endpoint, _) = server(json_response("403 Forbidden", body)).await;
            let runtime = ElevenLabsTtsRuntime::with_endpoint(
                Arc::new(JsonClient::new().expect("network client")),
                endpoint,
            );
            assert_eq!(
                runtime
                    .verify_audio_provider(
                        &request("voice").provider,
                        Some(&SecretValue::new("api-key-canary").expect("secret")),
                    )
                    .await
                    .expect("verification"),
                valid,
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn keeps_the_requested_previews_when_the_provider_sends_more() {
        let preview = |id: &str| {
            format!(
                r#"{{"generated_voice_id":"{id}","audio_base_64":"SUQzYXVkaW8=","duration_secs":2.5,"media_type":"audio/mpeg","language":"en"}}"#
            )
        };
        let body = format!(
            r#"{{"previews":[{},{},{}],"text":"Hello"}}"#,
            preview("one"),
            preview("two"),
            preview("three")
        );
        let (endpoint, _) = server(json_response("200 OK", &body)).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let previews = runtime
            .design_voice(
                &design_request(),
                &SecretValue::new("voice-design-canary").expect("secret"),
                &CancellationToken::new(),
            )
            .await
            .expect("voice design");
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].generated_voice_id, "one");
    }

    #[tokio::test]
    async fn verifies_credentials_from_http_status() {
        let (endpoint, captured) =
            server(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".to_vec()).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let provider = request("voice").provider;
        assert!(
            runtime
                .verify_audio_provider(
                    &provider,
                    Some(&SecretValue::new("verification-canary").expect("secret")),
                )
                .await
                .expect("verification")
        );
        {
            let captured = captured.lock().expect("captured request");
            let headers = String::from_utf8_lossy(&captured);
            assert!(
                headers
                    .starts_with("GET /v2/voices?page_size=1&include_total_count=false HTTP/1.1")
            );
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("xi-api-key: verification-canary")
            );
        }

        let (endpoint, _) =
            server(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\n{}".to_vec()).await;
        let runtime = ElevenLabsTtsRuntime::with_endpoint(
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
