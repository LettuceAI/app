use std::cmp::Reverse;

use lettuce_network::{
    JsonAuth, JsonClient, JsonClientError, JsonQueryParameter, JsonSecretHeader, RequestPolicy,
};
use lettuce_settings::{HeaderName, SecretValue};
use serde_json::Value;

use crate::{
    AudioProvider, AudioProviderConfig, VoiceDiscoveryError, gemini_tts, tts_catalog_models,
};

const MAX_MODEL_PAGES: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechModel {
    pub id: String,
    pub name: String,
}

/// The models an audio provider offers, in the order it prefers them. Linked
/// provider accounts are listed by `CloudTtsRuntime::fetch_catalog` instead.
pub async fn fetch_speech_models(
    network: &JsonClient,
    provider: &AudioProvider,
    credential: Option<&SecretValue>,
) -> Result<Vec<SpeechModel>, VoiceDiscoveryError> {
    let endpoint = provider.config.endpoint().unwrap_or_default();
    match &provider.config {
        AudioProviderConfig::Elevenlabs => {
            elevenlabs_models(network, &endpoint, credential, is_speech).await
        }
        AudioProviderConfig::FishTts => fish_models(network, &endpoint).await,
        AudioProviderConfig::OpenAiCompatible { .. } => {
            openai_models(network, &endpoint, credential).await
        }
        AudioProviderConfig::Gemini { project_id, .. } => {
            let project_id = project_id
                .as_deref()
                .ok_or(VoiceDiscoveryError::InvalidData {
                    reason: "gemini provider has no project id",
                })?;
            gemini_models(network, &endpoint, project_id, credential).await
        }
        AudioProviderConfig::FishSpeech { .. } | AudioProviderConfig::Kokoro { .. } => {
            Ok(tts_catalog_models(provider.config.provider_kind())
                .into_iter()
                .map(|model| SpeechModel {
                    id: model.id.to_owned(),
                    name: model.name.to_owned(),
                })
                .collect())
        }
        AudioProviderConfig::OpenRouter { .. }
        | AudioProviderConfig::NanoGpt { .. }
        | AudioProviderConfig::GeminiAudio { .. } => Err(VoiceDiscoveryError::InvalidData {
            reason: "linked providers list their models through their account",
        }),
    }
}

/// The voice design models the account can use. Empty when the provider does
/// not list any, and its own default applies then.
pub async fn fetch_voice_design_models(
    network: &JsonClient,
    provider: &AudioProvider,
    credential: Option<&SecretValue>,
) -> Result<Vec<SpeechModel>, VoiceDiscoveryError> {
    if !matches!(provider.config, AudioProviderConfig::Elevenlabs) {
        return Ok(Vec::new());
    }
    let endpoint = provider.config.endpoint().unwrap_or_default();
    elevenlabs_models(network, &endpoint, credential, |model| {
        model["model_id"]
            .as_str()
            .is_some_and(is_voice_design_model)
    })
    .await
}

pub(crate) fn is_voice_design_model(id: &str) -> bool {
    id.contains("_ttv_")
}

fn is_speech(model: &Value) -> bool {
    model["can_do_text_to_speech"].as_bool() == Some(true)
        && !model["model_id"]
            .as_str()
            .is_some_and(is_voice_design_model)
}

async fn elevenlabs_models(
    network: &JsonClient,
    endpoint: &str,
    credential: Option<&SecretValue>,
    wanted: impl Fn(&Value) -> bool,
) -> Result<Vec<SpeechModel>, VoiceDiscoveryError> {
    let auth = JsonAuth::Header {
        name: header_name("xi-api-key")?,
        value: key(credential)?,
    };
    let body = read(network, endpoint, "/v1/models", &[], auth, Vec::new()).await?;
    let models = body.as_array().ok_or(UNREADABLE)?;
    Ok(models
        .iter()
        .filter(|model| wanted(model))
        .filter_map(|model| {
            let id = model["model_id"].as_str().filter(|id| !id.is_empty())?;
            Some(SpeechModel {
                id: id.to_owned(),
                name: model["name"]
                    .as_str()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(id)
                    .to_owned(),
            })
        })
        .collect())
}

async fn fish_models(
    network: &JsonClient,
    endpoint: &str,
) -> Result<Vec<SpeechModel>, VoiceDiscoveryError> {
    let body = read(
        network,
        endpoint,
        "/openapi.json",
        &[],
        JsonAuth::None,
        Vec::new(),
    )
    .await?;
    let parameter = body["paths"]["/v1/tts"]["post"]["parameters"]
        .as_array()
        .and_then(|parameters| {
            parameters
                .iter()
                .find(|parameter| parameter["in"] == "header" && parameter["name"] == "model")
        })
        .ok_or(UNREADABLE)?;
    let default = parameter["schema"]["default"].as_str();
    let mut ids: Vec<&str> = parameter["schema"]["enum"]
        .as_array()
        .ok_or(UNREADABLE)?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    ids.reverse();
    ids.sort_by_key(|id| Reverse(Some(*id) == default));
    Ok(ids.into_iter().map(named_by_id).collect())
}

async fn openai_models(
    network: &JsonClient,
    endpoint: &str,
    credential: Option<&SecretValue>,
) -> Result<Vec<SpeechModel>, VoiceDiscoveryError> {
    let auth = match credential {
        Some(_) => JsonAuth::Bearer(key(credential)?),
        None => JsonAuth::None,
    };
    let body = read(network, endpoint, "/v1/models", &[], auth, Vec::new()).await?;
    let ids: Vec<&str> = body["data"]
        .as_array()
        .ok_or(UNREADABLE)?
        .iter()
        .filter_map(|model| model["id"].as_str().filter(|id| !id.is_empty()))
        .collect();
    let speech: Vec<&str> = ids
        .iter()
        .copied()
        .filter(|id| {
            let id = id.to_ascii_lowercase();
            id.contains("tts") || id.contains("speech")
        })
        .collect();
    let shown = if speech.is_empty() { ids } else { speech };
    Ok(shown.into_iter().map(named_by_id).collect())
}

async fn gemini_models(
    network: &JsonClient,
    endpoint: &str,
    project_id: &str,
    credential: Option<&SecretValue>,
) -> Result<Vec<SpeechModel>, VoiceDiscoveryError> {
    let mut models = Vec::new();
    let mut page_token: Option<String> = None;
    for _ in 0..MAX_MODEL_PAGES {
        let query: Vec<_> = page_token
            .as_deref()
            .map(|value| JsonQueryParameter {
                name: "pageToken",
                value,
            })
            .into_iter()
            .collect();
        let project = SecretValue::new(project_id.to_owned()).map_err(|_| {
            VoiceDiscoveryError::InvalidData {
                reason: "project id is not a valid header value",
            }
        })?;
        let body = read(
            network,
            endpoint,
            gemini_tts::VERTEX_MODELS_PATH,
            &query,
            JsonAuth::Bearer(key(credential)?),
            vec![JsonSecretHeader {
                name: header_name("x-goog-user-project")?,
                value: project,
            }],
        )
        .await?;
        models.extend(
            body["publisherModels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|model| model["name"].as_str()?.rsplit('/').next())
                .filter(|id| id.split('-').any(|part| part == "tts"))
                .map(named_by_id),
        );
        page_token = body["nextPageToken"]
            .as_str()
            .filter(|token| !token.is_empty())
            .map(str::to_owned);
        if page_token.is_none() {
            break;
        }
    }
    Ok(models)
}

const UNREADABLE: VoiceDiscoveryError = VoiceDiscoveryError::InvalidData {
    reason: "provider returned a model list that could not be read",
};

fn named_by_id(id: &str) -> SpeechModel {
    SpeechModel {
        id: id.to_owned(),
        name: id.to_owned(),
    }
}

fn header_name(name: &str) -> Result<HeaderName, VoiceDiscoveryError> {
    HeaderName::new(name).map_err(|_| VoiceDiscoveryError::InvalidData {
        reason: "auth header name is invalid",
    })
}

fn key(credential: Option<&SecretValue>) -> Result<SecretValue, VoiceDiscoveryError> {
    credential
        .ok_or(VoiceDiscoveryError::InvalidData {
            reason: "api key is missing",
        })?
        .with(|value| SecretValue::new(value.to_owned()))
        .map_err(|_| VoiceDiscoveryError::InvalidData {
            reason: "api key is not a valid header value",
        })
}

async fn read(
    network: &JsonClient,
    endpoint: &str,
    path: &str,
    query: &[JsonQueryParameter<'_>],
    auth: JsonAuth,
    headers: Vec<JsonSecretHeader>,
) -> Result<Value, VoiceDiscoveryError> {
    let response = network
        .get_json_with_query(
            endpoint,
            path,
            query,
            &[],
            auth,
            headers,
            RequestPolicy::BROWSE,
        )
        .await
        .map_err(|error| match error {
            JsonClientError::Transport { reason }
            | JsonClientError::ClientConfiguration { reason } => {
                VoiceDiscoveryError::Unavailable { reason }
            }
            _ => VoiceDiscoveryError::InvalidData {
                reason: "request url, body or response size was rejected by the http client",
            },
        })?;
    match response.status {
        200..=299 => serde_json::from_slice(&response.body).map_err(|error| {
            tracing::warn!(%error, "provider response is not valid json");
            UNREADABLE
        }),
        408 | 429 | 500..=599 => Err(VoiceDiscoveryError::Unavailable {
            reason: "provider returned a transient http status",
        }),
        status => {
            tracing::warn!(status, "provider refused to list its models");
            Err(VoiceDiscoveryError::InvalidData {
                reason: "provider returned a non-retryable http status",
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    async fn server(bodies: Vec<&'static str>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            for body in bodies {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                while !bytes.windows(4).any(|value| value == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).await.expect("read");
                    assert!(read > 0);
                    bytes.extend_from_slice(&buffer[..read]);
                }
                seen.lock()
                    .expect("requests")
                    .push(String::from_utf8_lossy(&bytes).to_ascii_lowercase());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("response");
            }
        });
        (endpoint, requests)
    }

    fn ids(models: &[SpeechModel]) -> Vec<&str> {
        models.iter().map(|model| model.id.as_str()).collect()
    }

    fn secret() -> SecretValue {
        SecretValue::new("models-canary").expect("secret")
    }

    #[tokio::test]
    async fn elevenlabs_lists_only_models_that_can_speak() {
        const BODY: &str = r#"[{"model_id":"eleven_v9","name":"Eleven v9","can_do_text_to_speech":true},{"model_id":"eleven_english_sts_v2","name":"Changer","can_do_text_to_speech":false},{"model_id":"eleven_ttv_v9","name":"Design v9","can_do_text_to_speech":false}]"#;
        let network = JsonClient::new().expect("network client");
        let (endpoint, requests) = server(vec![BODY, BODY]).await;
        let speech = elevenlabs_models(&network, &endpoint, Some(&secret()), is_speech)
            .await
            .expect("speech models");
        assert_eq!(
            speech,
            [SpeechModel {
                id: "eleven_v9".into(),
                name: "Eleven v9".into()
            }]
        );
        let design = elevenlabs_models(&network, &endpoint, Some(&secret()), |model| {
            model["model_id"]
                .as_str()
                .is_some_and(is_voice_design_model)
        })
        .await
        .expect("design models");
        assert_eq!(ids(&design), ["eleven_ttv_v9"]);
        let requests = requests.lock().expect("requests");
        assert!(requests[0].starts_with("get /v1/models http/1.1"));
        assert!(requests[0].contains("xi-api-key: models-canary"));
    }

    #[tokio::test]
    async fn fish_models_come_from_its_published_definition() {
        let (endpoint, requests) = server(vec![
            r#"{"paths":{"/v1/tts":{"post":{"parameters":[{"in":"header","name":"model","schema":{"default":"s3-pro","enum":["s1","s3-pro","s3-pro-free"]}}]}}}}"#,
        ])
        .await;
        let models = fish_models(&JsonClient::new().expect("network client"), &endpoint)
            .await
            .expect("models");
        assert_eq!(ids(&models), ["s3-pro", "s3-pro-free", "s1"]);
        assert!(requests.lock().expect("requests")[0].starts_with("get /openapi.json http/1.1"));
    }

    #[tokio::test]
    async fn compatible_servers_show_every_model_when_none_names_speech() {
        let network = JsonClient::new().expect("network client");
        let (endpoint, requests) = server(vec![
            r#"{"data":[{"id":"gpt-9"},{"id":"gpt-9-mini-tts"}]}"#,
            r#"{"data":[{"id":"kokoro"}]}"#,
        ])
        .await;
        let named = openai_models(&network, &endpoint, Some(&secret()))
            .await
            .expect("models");
        assert_eq!(ids(&named), ["gpt-9-mini-tts"]);
        let unnamed = openai_models(&network, &endpoint, None)
            .await
            .expect("models");
        assert_eq!(ids(&unnamed), ["kokoro"]);
        let requests = requests.lock().expect("requests");
        assert!(requests[0].contains("authorization: bearer models-canary"));
        assert!(!requests[1].contains("authorization"));
    }

    #[tokio::test]
    async fn gemini_reads_every_page_of_the_publisher_models() {
        let (endpoint, requests) = server(vec![
            r#"{"publisherModels":[{"name":"publishers/google/models/gemini-9-flash"},{"name":"publishers/google/models/gemini-9-flash-tts"}],"nextPageToken":"more"}"#,
            r#"{"publisherModels":[{"name":"publishers/google/models/gemini-9-pro-tts"}]}"#,
        ])
        .await;
        let models = gemini_models(
            &JsonClient::new().expect("network client"),
            &endpoint,
            "project-canary",
            Some(&secret()),
        )
        .await
        .expect("models");
        assert_eq!(ids(&models), ["gemini-9-flash-tts", "gemini-9-pro-tts"]);
        let requests = requests.lock().expect("requests");
        assert!(requests[0].starts_with("get /v1beta1/publishers/google/models http/1.1"));
        assert!(
            requests[1]
                .starts_with("get /v1beta1/publishers/google/models?pagetoken=more http/1.1")
        );
        assert!(requests[0].contains("x-goog-user-project: project-canary"));
    }
}
