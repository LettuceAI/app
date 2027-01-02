use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use lettuce_jobs::handle::CancellationToken;
use lettuce_network::{
    JsonAuth, JsonClient, JsonClientError, JsonQueryParameter, JsonSecretHeader, RequestPolicy,
};
use lettuce_settings::{HeaderName, SecretValue};
use serde::{Deserialize, Serialize};

use crate::{
    AudioProvider, AudioProviderConfig, AudioProviderVerificationError, AudioProviderVerifier,
    DiscoveredVoiceDraft, RuntimeSynthesis, SynthesisRequest, TtsRuntime, TtsRuntimeError,
    VoiceDiscovery, VoiceDiscoveryError,
};

#[derive(Debug, Clone)]
pub struct FishTtsRuntime {
    network: Arc<JsonClient>,
    endpoint_override: Option<String>,
}

impl FishTtsRuntime {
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
struct FishProsodyControl {
    speed: f32,
    volume: i32,
    normalize_loudness: bool,
}

#[derive(Serialize)]
struct FishTtsRequest<'a> {
    text: &'a str,
    reference_id: &'a str,
    format: &'static str,
    sample_rate: u32,
    mp3_bitrate: u32,
    normalize: bool,
    latency: &'static str,
    prosody: FishProsodyControl,
}

#[derive(Deserialize)]
struct FishModelsResponse {
    items: Vec<FishModel>,
}

#[derive(Deserialize)]
struct FishModel {
    #[serde(rename = "_id")]
    id: String,
    title: String,
    #[serde(default, rename = "type")]
    model_type: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    languages: Vec<String>,
    #[serde(default)]
    description: String,
}

#[async_trait]
impl AudioProviderVerifier for FishTtsRuntime {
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
        if !matches!(&provider.config, AudioProviderConfig::FishTts) {
            return Err(AudioProviderVerificationError::InvalidInput {
                reason: "provider config is not the expected kind",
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
        let response = self
            .network
            .get_json_with_query(
                &self.endpoint(provider),
                "/model",
                &[
                    JsonQueryParameter {
                        name: "self",
                        value: "true",
                    },
                    JsonQueryParameter {
                        name: "page_size",
                        value: "1",
                    },
                ],
                &[],
                JsonAuth::Bearer(auth),
                Vec::new(),
                RequestPolicy::PROBE,
            )
            .await
            .map_err(map_verification_network)?;
        Ok((200..300).contains(&response.status))
    }
}

#[async_trait]
impl VoiceDiscovery for FishTtsRuntime {
    async fn fetch_configured_voices(
        &self,
        provider: &AudioProvider,
        credential: &SecretValue,
    ) -> Result<Vec<DiscoveredVoiceDraft>, VoiceDiscoveryError> {
        provider.validate().map_err(|error| {
            tracing::warn!(%error, "provider configuration is invalid");
            VoiceDiscoveryError::InvalidData {
                reason: "provider configuration is invalid",
            }
        })?;
        if !matches!(&provider.config, AudioProviderConfig::FishTts) {
            return Err(VoiceDiscoveryError::InvalidData {
                reason: "provider config is not the expected kind",
            });
        }
        let auth = credential
            .with(|value| SecretValue::new(value.to_owned()))
            .map_err(|_| VoiceDiscoveryError::InvalidData {
                reason: "api key is not a valid header value",
            })?;
        let response = self
            .network
            .get_json_with_query(
                &self.endpoint(provider),
                "/model",
                &[
                    JsonQueryParameter {
                        name: "self",
                        value: "true",
                    },
                    JsonQueryParameter {
                        name: "page_size",
                        value: "100",
                    },
                    JsonQueryParameter {
                        name: "sort_by",
                        value: "created_at",
                    },
                ],
                &[],
                JsonAuth::Bearer(auth),
                Vec::new(),
                RequestPolicy::PROBE,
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
        let response: FishModelsResponse =
            serde_json::from_slice(&response.body).map_err(|error| {
                tracing::warn!(%error, "provider response is not valid json");
                VoiceDiscoveryError::InvalidData {
                    reason: "provider response is not valid json",
                }
            })?;
        response
            .items
            .into_iter()
            .filter(|model| model.model_type.as_deref().unwrap_or("tts") == "tts")
            .filter(|model| model.state.as_deref() != Some("failed"))
            .map(|model| {
                let mut labels = BTreeMap::new();
                if let Some(state) = model.state {
                    labels.insert("state".into(), state);
                }
                if !model.tags.is_empty() {
                    labels.insert("tags".into(), model.tags.join(", "));
                }
                if !model.languages.is_empty() {
                    labels.insert("languages".into(), model.languages.join(", "));
                }
                let description = model.description.trim();
                if !description.is_empty() {
                    labels.insert("description".into(), description.to_owned());
                }
                labels.insert("category".into(), "library".into());
                labels.insert("engine".into(), "fish".into());
                let voice = DiscoveredVoiceDraft {
                    voice_id: model.id,
                    name: model.title,
                    preview_url: None,
                    labels,
                };
                voice.validate()?;
                Ok(voice)
            })
            .collect()
    }
}

#[async_trait]
impl TtsRuntime for FishTtsRuntime {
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
        if !matches!(&request.provider.config, AudioProviderConfig::FishTts) {
            return Err(TtsRuntimeError::Rejected {
                reason: "request provider config is not the fish tts kind",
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
        let model =
            SecretValue::new(request.model_id.clone()).map_err(|_| TtsRuntimeError::Rejected {
                reason: "model id cannot be held as a secret value",
            })?;
        let speed = request
            .prompt
            .as_deref()
            .and_then(parse_speed_from_prompt)
            .unwrap_or(1.0)
            .clamp(0.7, 1.3);
        let body = serde_json::to_vec(&FishTtsRequest {
            text: &request.text,
            reference_id: &request.voice_id,
            format: "mp3",
            sample_rate: 44_100,
            mp3_bitrate: 128,
            normalize: true,
            latency: "normal",
            prosody: FishProsodyControl {
                speed,
                volume: 0,
                normalize_loudness: true,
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
        let endpoint = self.endpoint(&request.provider);
        let response = tokio::select! {
            response = self.network.post_json(
                &endpoint,
                "/v1/tts",
                body,
                &[],
                JsonAuth::Bearer(auth),
                vec![JsonSecretHeader {
                    name: HeaderName::new("model").map_err(|_| TtsRuntimeError::Rejected { reason: "auth header name is invalid" })?,
                    value: model,
                }],
                RequestPolicy::GENERATION,
            ) => response.map_err(map_network)?,
            () = cancellation.cancelled() => return Err(TtsRuntimeError::Cancelled),
        };
        if !(200..300).contains(&response.status) {
            return Err(match response.status {
                408 | 429 | 500..=599 => TtsRuntimeError::ProviderUnavailable {
                    status: response.status,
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

fn parse_speed_from_prompt(prompt: &str) -> Option<f32> {
    serde_json::from_str::<serde_json::Value>(prompt)
        .ok()
        .and_then(|value| value.get("speed").and_then(serde_json::Value::as_f64))
        .map(|value| value as f32)
        .filter(|value| value.is_finite() && *value > 0.0)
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

    fn request(prompt: Option<&str>) -> SynthesisRequest {
        SynthesisRequest {
            id: RequestId::new(),
            provider: AudioProvider {
                id: AudioProviderId::new(),
                secret_owner_id: SecretOwnerId::new(),
                label: "Fish Audio".into(),
                api_key_ref: Some(SecretRef::new()),
                config: AudioProviderConfig::FishTts,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            model_id: "s2-pro".into(),
            voice_id: "reference-canary".into(),
            prompt: prompt.map(str::to_owned),
            text: "Keep authored spacing.".into(),
            output_asset_id: AssetId::new(),
            output_policy: TtsOutputPolicy::Retained,
            created_at: TimestampMillis::new(1),
        }
    }

    #[tokio::test]
    async fn sends_legacy_headers_payload_and_clamped_speed() {
        let (endpoint, captured) =
            server(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nID3audio".to_vec()).await;
        let runtime = FishTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let result = runtime
            .synthesize(
                &request(Some(r#"{"speed": 2.5}"#)),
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
        assert!(headers.starts_with("POST /v1/tts HTTP/1.1"));
        let lowered = headers.to_ascii_lowercase();
        assert!(lowered.contains("authorization: bearer api-key-canary"));
        assert!(lowered.contains("model: s2-pro"));
        let value: serde_json::Value =
            serde_json::from_slice(&captured[split + 4..]).expect("request JSON");
        assert_eq!(value["text"], "Keep authored spacing.");
        assert_eq!(value["reference_id"], "reference-canary");
        assert_eq!(value["format"], "mp3");
        assert_eq!(value["sample_rate"], 44_100);
        assert_eq!(value["mp3_bitrate"], 128);
        assert_eq!(value["normalize"], true);
        assert_eq!(value["latency"], "normal");
        assert_eq!(value["prosody"]["speed"], 1.3);
        assert_eq!(value["prosody"]["volume"], 0);
        assert_eq!(value["prosody"]["normalize_loudness"], true);
    }

    #[tokio::test]
    async fn rejects_provider_errors_and_preflight_cancellation() {
        let (endpoint, _) =
            server(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\n\r\n{}".to_vec()).await;
        let runtime = FishTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let credential = SecretValue::new("secret").expect("secret");
        assert!(matches!(
            runtime
                .synthesize(&request(None), Some(&credential), &CancellationToken::new(),)
                .await,
            Err(TtsRuntimeError::ProviderRejected { status: 400 })
        ));
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(matches!(
            runtime
                .synthesize(&request(None), Some(&credential), &cancellation)
                .await,
            Err(TtsRuntimeError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn discovers_configured_tts_models_with_legacy_filters_and_labels() {
        let body = br#"{"items":[{"_id":"voice-1","title":"Narrator","type":"tts","state":"trained","tags":["warm","calm"],"languages":["en","de"],"description":"  Studio voice  "},{"_id":"singing","title":"Singer","type":"svc","state":"trained"},{"_id":"failed","title":"Failed","type":"tts","state":"failed"},{"_id":"voice-2","title":"Default Type","description":""}],"has_more":false}"#;
        let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let response = headers
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect();
        let (endpoint, captured) = server(response).await;
        let runtime = FishTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let provider = request(None).provider;
        let voices = runtime
            .fetch_configured_voices(
                &provider,
                &SecretValue::new("api-key-canary").expect("secret"),
            )
            .await
            .expect("voice discovery");
        assert_eq!(voices.len(), 2);
        assert_eq!(voices[0].voice_id, "voice-1");
        assert_eq!(voices[0].name, "Narrator");
        assert_eq!(voices[0].preview_url, None);
        assert_eq!(voices[0].labels["state"], "trained");
        assert_eq!(voices[0].labels["tags"], "warm, calm");
        assert_eq!(voices[0].labels["languages"], "en, de");
        assert_eq!(voices[0].labels["description"], "Studio voice");
        assert_eq!(voices[0].labels["category"], "library");
        assert_eq!(voices[0].labels["engine"], "fish");
        assert_eq!(voices[1].voice_id, "voice-2");
        let captured = captured.lock().expect("captured request");
        let captured = String::from_utf8_lossy(&captured);
        assert!(
            captured.starts_with("GET /model?self=true&page_size=100&sort_by=created_at HTTP/1.1")
        );
        assert!(
            captured
                .to_ascii_lowercase()
                .contains("authorization: bearer api-key-canary")
        );
    }

    #[tokio::test]
    async fn keeps_the_first_configured_model_page_like_legacy() {
        let items = (0..120)
            .map(|index| format!(r#"{{"_id":"voice-{index}","title":"Voice {index}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let body = format!(r#"{{"items":[{items}],"has_more":true}}"#);
        let body = body.as_bytes();
        let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let response = headers
            .into_bytes()
            .into_iter()
            .chain(body.iter().copied())
            .collect();
        let (endpoint, _) = server(response).await;
        let runtime = FishTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let voices = runtime
            .fetch_configured_voices(
                &request(None).provider,
                &SecretValue::new("secret").expect("secret"),
            )
            .await
            .expect("first page");
        assert_eq!(voices.len(), 120);
        assert_eq!(voices[0].voice_id, "voice-0");
    }

    #[tokio::test]
    async fn verifies_credentials_from_http_status() {
        let (endpoint, captured) =
            server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec()).await;
        let runtime = FishTtsRuntime::with_endpoint(
            Arc::new(JsonClient::new().expect("network client")),
            endpoint,
        );
        let provider = request(None).provider;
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
            assert!(headers.starts_with("GET /model?self=true&page_size=1 HTTP/1.1"));
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer verification-canary")
            );
        }

        let (endpoint, _) =
            server(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\n{}".to_vec()).await;
        let runtime = FishTtsRuntime::with_endpoint(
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

    #[test]
    fn preserves_legacy_speed_prompt_rules() {
        assert_eq!(
            parse_speed_from_prompt(r#"{"speed": 0.1}"#)
                .expect("positive finite speed")
                .clamp(0.7, 1.3),
            0.7
        );
        assert_eq!(parse_speed_from_prompt(r#"{"speed": 1.15}"#), Some(1.15));
        assert_eq!(parse_speed_from_prompt(r#"{"speed": -1}"#), None);
        assert_eq!(parse_speed_from_prompt(r#"{"speed": "fast"}"#), None);
        assert_eq!(parse_speed_from_prompt("not JSON"), None);
    }
}
