use std::borrow::Cow;

use lettuce_models::{ProviderAccount, ProviderConfig, ProviderProtocol};
use lettuce_network::{JsonClient, JsonResponse};
use lettuce_settings::{HeaderName, SecretStore};

use crate::common::{
    ACCEPT_ONLY, AdapterError, AuthPlan, Credentials, custom_config, load_auth,
    load_secret_headers, probe_policy,
};
use crate::descriptor::KeyVerification;
use crate::providers::anthropic_messages::ANTHROPIC_HEADERS;

enum Probe {
    Get { path: Cow<'static, str> },
    PostNull { path: Cow<'static, str> },
    AlwaysValid,
}

fn versioned(endpoint: &str, versioned: &'static str, bare: &'static str) -> &'static str {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.ends_with("/v1") || trimmed.ends_with("/v1beta") {
        bare
    } else {
        versioned
    }
}

/// The key-verification probes: which URL is hit, with which credential
/// header, and how the status is judged.
pub(crate) async fn verify_api_key<S: SecretStore + ?Sized>(
    secret_store: &S,
    network: &JsonClient,
    account: &ProviderAccount,
) -> Result<KeyVerification, AdapterError> {
    let kind = account.provider_kind.to_ascii_lowercase();
    if matches!(kind.as_str(), "comfyui" | "automatic1111") {
        crate::images::local::list_models(secret_store, network, account).await?;
        return Ok(KeyVerification {
            valid: true,
            status: Some(200),
            error: None,
        });
    }
    let credentials = Credentials::from(account);
    let descriptor =
        crate::catalog::provider_descriptor(&kind).ok_or_else(|| AdapterError::rejected())?;
    let endpoint = account
        .endpoint
        .as_deref()
        .or(descriptor.default_endpoint)
        .ok_or_else(|| AdapterError::rejected())?;
    let (probe, auth_plan, headers): (
        Probe,
        AuthPlan,
        &'static [lettuce_network::JsonStaticHeader],
    ) = match (descriptor.protocol, kind.as_str()) {
        (_, "chutes" | "chutes.ai") => (Probe::AlwaysValid, AuthPlan::None, &ACCEPT_ONLY),
        (_, "openrouter") => (
            Probe::Get {
                path: Cow::Borrowed("/v1/key"),
            },
            AuthPlan::Bearer,
            &ACCEPT_ONLY,
        ),
        (_, "groq") => (
            Probe::Get {
                path: Cow::Borrowed(if endpoint.trim_end_matches('/').ends_with("/openai") {
                    "/v1/models"
                } else {
                    "/openai/v1/models"
                }),
            },
            AuthPlan::Bearer,
            &ACCEPT_ONLY,
        ),
        (ProviderProtocol::Gemini, _) => (
            Probe::Get {
                path: Cow::Borrowed("/models"),
            },
            AuthPlan::Header(
                HeaderName::new("x-goog-api-key").map_err(|_| AdapterError::rejected())?,
            ),
            &ACCEPT_ONLY,
        ),
        (_, "zai" | "z.ai") => (
            Probe::PostNull {
                path: Cow::Borrowed("/chat/completions"),
            },
            AuthPlan::Bearer,
            &ACCEPT_ONLY,
        ),
        (_, "nanogpt") => (
            Probe::PostNull {
                path: Cow::Borrowed(versioned(
                    endpoint,
                    "/v1/chat/completions",
                    "/chat/completions",
                )),
            },
            AuthPlan::Bearer,
            &ACCEPT_ONLY,
        ),
        (_, "mistral") => (
            Probe::Get {
                path: Cow::Borrowed(versioned(endpoint, "/v1/models", "/models")),
            },
            AuthPlan::Header(HeaderName::new("x-api-key").map_err(|_| AdapterError::rejected())?),
            &ACCEPT_ONLY,
        ),
        (ProviderProtocol::Anthropic, "anthropic") => (
            Probe::Get {
                path: Cow::Borrowed(versioned(endpoint, "/v1/models", "/models")),
            },
            AuthPlan::Header(HeaderName::new("x-api-key").map_err(|_| AdapterError::rejected())?),
            &ANTHROPIC_HEADERS,
        ),
        (_, "custom" | "custom-anthropic") => {
            let config = custom_config(&account.config)?;
            (
                Probe::PostNull {
                    path: Cow::Owned(config.chat_path.clone()),
                },
                crate::common::custom_auth_plan(&config.auth),
                if descriptor.protocol == ProviderProtocol::Anthropic {
                    &ANTHROPIC_HEADERS
                } else {
                    &ACCEPT_ONLY
                },
            )
        }
        (ProviderProtocol::OpenAiCompatible, _) => (
            Probe::Get {
                path: Cow::Borrowed(versioned(endpoint, "/v1/models", "/models")),
            },
            AuthPlan::Bearer,
            &ACCEPT_ONLY,
        ),
        (ProviderProtocol::Ollama, _) => (
            Probe::Get {
                path: Cow::Borrowed("/api/tags"),
            },
            AuthPlan::OptionalBearer,
            &ACCEPT_ONLY,
        ),
        _ => return Err(AdapterError::rejected()),
    };
    if matches!(probe, Probe::AlwaysValid) {
        return Ok(KeyVerification {
            valid: true,
            status: None,
            error: None,
        });
    }
    if credentials.api_key_ref.is_none() && !matches!(auth_plan, AuthPlan::OptionalBearer) {
        return Ok(KeyVerification {
            valid: false,
            status: None,
            error: None,
        });
    }
    if !matches!(
        account.config,
        ProviderConfig::Standard | ProviderConfig::Custom(_) | ProviderConfig::Ollama(_)
    ) {
        return Err(AdapterError::rejected());
    }
    let auth = load_auth(auth_plan, secret_store, &credentials).await?;
    let secret_headers = load_secret_headers(secret_store, &credentials).await?;
    let mut sensitive = Vec::new();
    let auth_value = match &auth {
        lettuce_network::JsonAuth::Bearer(value)
        | lettuce_network::JsonAuth::Header { value, .. }
        | lettuce_network::JsonAuth::Query { value, .. } => Some(value),
        lettuce_network::JsonAuth::None => None,
    };
    for value in auth_value
        .into_iter()
        .chain(secret_headers.iter().map(|header| &header.value))
    {
        sensitive.push(
            value
                .with(|secret| lettuce_settings::SecretValue::new(secret))
                .map_err(|_| AdapterError::rejected())?,
        );
    }
    let policy = probe_policy(&credentials);
    let endpoint = match descriptor.protocol {
        ProviderProtocol::Ollama => crate::providers::ollama::api_base(endpoint),
        _ => Cow::Borrowed(endpoint),
    };
    let (response, post) = match probe {
        Probe::Get { path } => (
            network
                .get_json(&endpoint, &path, headers, auth, secret_headers, policy)
                .await?,
            false,
        ),
        Probe::PostNull { path } => {
            let (target, path) = crate::common::request_target(endpoint, path);
            (
                network
                    .post_json(
                        &target,
                        &path,
                        b"null".to_vec(),
                        headers,
                        auth,
                        secret_headers,
                        policy,
                    )
                    .await?,
                true,
            )
        }
        Probe::AlwaysValid => unreachable!("handled above"),
    };
    let mut result = judge(&response, post);
    if let Some(message) = &mut result.error {
        for value in sensitive {
            value.with(|secret| redact(message, secret));
        }
    }
    Ok(result)
}

pub(crate) fn redact(message: &mut String, secret: &str) {
    *message = message.replace(secret, "[REDACTED]");
    if let Ok(encoded) = serde_json::to_string(secret) {
        *message = message.replace(&encoded[1..encoded.len() - 1], "[REDACTED]");
    }
    let encode = |space: &str, lower: bool| {
        secret
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    (byte as char).to_string()
                } else if byte == b' ' {
                    space.to_owned()
                } else if lower {
                    format!("%{byte:02x}")
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect::<String>()
    };
    for encoded in [
        encode("%20", false),
        encode("%20", true),
        encode("+", false),
        encode("+", true),
    ] {
        *message = message.replace(&encoded, "[REDACTED]");
    }
}

fn judge(response: &JsonResponse, post: bool) -> KeyVerification {
    if (200..300).contains(&response.status)
        && let Some(status) = crate::common::body_error_status(&response.body)
        && (!post || matches!(status, 401 | 403))
    {
        return KeyVerification {
            valid: false,
            status: Some(status),
            error: provider_error(&response.body),
        };
    }
    let status = response.status;
    let valid = if post {
        !matches!(status, 401 | 403)
    } else {
        match status {
            200 => true,
            401 | 403 => false,
            _ => serde_json::from_slice::<serde_json::Value>(&response.body)
                .ok()
                .and_then(|json| json.get("data")?.as_array().map(|items| !items.is_empty()))
                .unwrap_or(false),
        }
    };
    KeyVerification {
        valid,
        status: Some(status),
        error: if valid {
            None
        } else {
            provider_error(&response.body)
        },
    }
}

pub(crate) fn provider_error(body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    if let Some(error) = json.get("error") {
        return Some(match error {
            serde_json::Value::String(message) => message.clone(),
            serde_json::Value::Object(object) => object
                .get("message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| object.get("type").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .unwrap_or_else(|| error.to_string()),
            other => other.to_string(),
        });
    }
    json.get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, body: &str) -> JsonResponse {
        JsonResponse {
            status,
            body: body.as_bytes().to_vec(),
            request_id: None,
            retry_after: None,
            content_type: None,
        }
    }

    #[test]
    fn openai_compatible_verification_rejects_an_auth_error_inside_a_successful_response() {
        let reply = response(200, r#"{"error":{"code":401,"message":"Invalid key"}}"#);
        for post in [false, true] {
            let result = judge(&reply, post);
            assert!(!result.valid);
            assert_eq!(result.error.as_deref(), Some("Invalid key"));
        }
    }

    #[test]
    fn invalid_key_keeps_provider_error_text() {
        let result = judge(
            &response(401, r#"{"error":{"message":"Your API key was refused"}}"#),
            false,
        );
        assert!(!result.valid);
        assert!(format!("{result:?}").contains("Your API key was refused"));
    }

    #[test]
    fn credentials_are_redacted_in_plain_and_query_encoded_errors() {
        let mut message = "refused a+/= b and a%2B%2F%3D%20b and a%2b%2f%3d+b".to_owned();
        redact(&mut message, "a+/= b");
        assert_eq!(message, "refused [REDACTED] and [REDACTED] and [REDACTED]");
    }

    #[test]
    fn error_json_without_string_fields_preserves_legacy_text() {
        for error in [
            serde_json::json!({"message": 7, "type": "quota"}),
            serde_json::json!({"quota": 0}),
            serde_json::json!([1, 2]),
            serde_json::json!(false),
        ] {
            let body = serde_json::json!({"error":error}).to_string();
            let expected = error
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| error.to_string());
            assert_eq!(provider_error(body.as_bytes()), Some(expected));
        }
    }

    #[test]
    fn json_fallback_redacts_escaped_credentials() {
        let secret = "a\"b\\c";
        let mut message = serde_json::json!({"unexpected":secret}).to_string();
        redact(&mut message, secret);
        assert_eq!(message, r#"{"unexpected":"[REDACTED]"}"#);
    }

    #[test]
    fn judges_like_legacy() {
        assert!(judge(&response(200, "{}"), false).valid);
        assert!(!judge(&response(401, "{}"), false).valid);
        assert!(!judge(&response(403, "{}"), false).valid);
        assert!(judge(&response(404, r#"{"data":[{"id":"m"}]}"#), false).valid);
        assert!(!judge(&response(500, r#"{"data":[]}"#), false).valid);
        assert!(judge(&response(400, "{}"), true).valid);
        assert!(!judge(&response(401, "{}"), true).valid);
    }
}
