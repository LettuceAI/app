pub mod local_network;
#[cfg(test)]
mod mutation_tests;
pub(super) mod mutations;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use lettuce_contracts::{self as dto, ApiError, ApiErrorCode};
use lettuce_models::{ModelCatalog, ProviderAccount, ProviderAccountRepository, ProviderConfig};
use lettuce_providers::ProviderRequestError;
use lettuce_settings::{
    InMemorySecretStore, SecretOwnerId, SecretPurpose, SecretRecord, SecretRef, SecretState,
    SecretStore, SecretValue,
};
use lettuce_types::{ProviderAccountId, Revision};

use super::ApiContext;
use super::error::{api_error, invalid_field, parse_id};

pub async fn provider_catalog(
    context: &ApiContext,
) -> Result<dto::ProviderCatalogContract, ApiError> {
    let _ = context;
    Ok(crate::generation::provider_runtime::provider_catalog_contract())
}

pub async fn provider_accounts_list(
    context: &ApiContext,
) -> Result<Vec<dto::ProviderAccountView>, ApiError> {
    let accounts = context
        .blocking(|context| {
            context
                .backend()
                .database()
                .provider_accounts()
                .map_err(|_| api_error(ApiErrorCode::Internal, "provider accounts cannot be read"))
        })
        .await?;
    let mut views = Vec::with_capacity(accounts.len());
    for account in accounts {
        let keys = credential_status(context, &account).await?;
        views.push(account_view(account, keys)?);
    }
    Ok(views)
}

fn remove_secret_references(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            object.remove("api_key_ref");
            for value in object.values_mut() {
                remove_secret_references(value);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                remove_secret_references(value);
            }
        }
        _ => {}
    }
}

pub(super) async fn account(context: &ApiContext, id: String) -> Result<ProviderAccount, ApiError> {
    let id: ProviderAccountId = parse_id(&id, "account_id")?;
    context
        .blocking(move |context| {
            ProviderAccountRepository::get(context.backend().database(), id)
                .map_err(|_| api_error(ApiErrorCode::Internal, "provider account cannot be read"))?
                .ok_or_else(|| api_error(ApiErrorCode::NotFound, "provider account does not exist"))
        })
        .await
}

pub(super) fn request_error(error: ProviderRequestError) -> ApiError {
    api_error(
        match error {
            ProviderRequestError::Unsupported { .. } => ApiErrorCode::Unsupported,
            ProviderRequestError::Rejected { .. } | ProviderRequestError::CredentialRejected => {
                ApiErrorCode::InvalidInput
            }
            ProviderRequestError::Unavailable { .. } => ApiErrorCode::Unavailable,
            ProviderRequestError::Malformed { .. } => ApiErrorCode::Malformed,
        },
        error.to_string(),
    )
}

fn verified(value: lettuce_providers::KeyVerification) -> Result<dto::ProviderVerified, ApiError> {
    if value.valid {
        return Ok(dto::ProviderVerified {
            valid: true,
            status: value.status,
        });
    }
    let provider_message = value.error.filter(|message| !message.trim().is_empty());
    Err(ApiError {
        code: ApiErrorCode::InvalidInput,
        message: "provider verification failed".into(),
        details: Some(dto::ApiErrorDetails::ProviderVerification {
            status: value.status,
            reason: provider_message
                .is_none()
                .then_some(if value.status.is_none() {
                    dto::ProviderVerificationReason::MissingApiKey
                } else {
                    dto::ProviderVerificationReason::InvalidApiKey
                }),
            provider_message,
        }),
    })
}

pub async fn provider_verify(
    context: &ApiContext,
    request: dto::ProviderVerifyRequest,
) -> Result<dto::ProviderVerified, ApiError> {
    match request {
        dto::ProviderVerifyRequest::Saved { account_id } => {
            let account = active_account(context, account_id).await?;
            verified(
                super::models::ollama::remote_providers(context)?
                    .verify_api_key(&account)
                    .await
                    .map_err(request_error)?,
            )
        }
        dto::ProviderVerifyRequest::Draft { draft } => {
            let descriptor = lettuce_providers::provider_descriptor(&draft.provider_kind)
                .ok_or_else(|| invalid_field("draft.provider_kind", "unknown provider kind"))?;
            let config = provider_config(&draft.provider_kind, draft.config)
                .map_err(|_| invalid_field("draft.config", "invalid provider configuration"))?;
            let now = context.clock().now();
            let owner = SecretOwnerId::new();
            let reference = SecretRef::new();
            let store = Arc::new(InMemorySecretStore::new());
            let key = draft
                .api_key
                .filter(|key| !key.trim().is_empty())
                .map(|key| SecretValue::new(key.trim()))
                .transpose()
                .map_err(|_| invalid_field("draft.api_key", "invalid API key"))?;
            let has_key = key.is_some();
            let account = ProviderAccount {
                id: ProviderAccountId::new(),
                secret_owner_id: owner,
                provider_kind: descriptor.kind.into(),
                protocol: descriptor.protocol,
                label: descriptor.display_name.into(),
                endpoint: draft.base_url,
                enabled: true,
                streaming_enabled: true,
                allow_invalid_tls: false,
                api_key_ref: has_key.then_some(reference),
                secret_headers: Vec::new(),
                config,
                revision: Revision::INITIAL,
                created_at: now,
                updated_at: now,
            };
            lettuce_models::validate_provider_connection(&account)
                .map_err(|_| invalid_field("draft", "invalid provider connection"))?;
            if let Some(key) = key {
                store
                    .put(
                        SecretRecord::new(reference, SecretPurpose::ProviderApiKey { owner }),
                        key,
                        None,
                    )
                    .await
                    .map_err(|_| {
                        api_error(
                            ApiErrorCode::Unavailable,
                            "draft credential cannot be prepared",
                        )
                    })?;
            }
            let tls = context
                .blocking(|context| {
                    context.backend().tls_policy().map_err(|_| {
                        api_error(ApiErrorCode::Unavailable, "TLS settings cannot be read")
                    })
                })
                .await?;
            let network = lettuce_network::JsonClient::with_tls(&tls).map_err(|_| {
                api_error(ApiErrorCode::Unavailable, "provider client cannot be built")
            })?;
            let providers = lettuce_providers::RemoteProviders::new(store, Arc::new(network));
            verified(
                providers
                    .verify_api_key(&account)
                    .await
                    .map_err(request_error)?,
            )
        }
    }
}

pub async fn provider_openrouter_endpoints(
    context: &ApiContext,
    request: dto::ProviderOpenRouterEndpointsRequest,
) -> Result<Vec<dto::ProviderOpenRouterEndpoint>, ApiError> {
    super::models::ollama::remote_providers(context)?
        .openrouter_public_endpoints(request.model.trim())
        .await
        .map(|endpoints| {
            endpoints
                .into_iter()
                .map(|endpoint| dto::ProviderOpenRouterEndpoint {
                    id: endpoint.id,
                    name: endpoint.name,
                    prompt_price: endpoint.prompt_price,
                    completion_price: endpoint.completion_price,
                    context_length: endpoint.context_length,
                    uptime_last_30m: endpoint.uptime_last_30m,
                    supports_prompt_caching: endpoint.supports_prompt_caching,
                    cache_read_price: endpoint.cache_read_price,
                    cache_write_price: endpoint.cache_write_price,
                })
                .collect()
        })
        .map_err(request_error)
}

pub async fn certificates_list(context: &ApiContext) -> Result<dto::CertificatesView, ApiError> {
    context
        .blocking(|context| {
            let (certificates, revision) = context
                .backend()
                .database()
                .certificates_with_revision()
                .map_err(self::mutations::model_error)?;
            Ok(certificate_view(certificates, revision))
        })
        .await
}

pub(super) fn certificate_view(
    certificates: Vec<lettuce_settings::TrustedCertificate>,
    revision: Revision,
) -> dto::CertificatesView {
    dto::CertificatesView {
        certificates: certificates
            .into_iter()
            .map(|certificate| {
                let valid = lettuce_network::validate_tls_policy(&lettuce_network::TlsPolicy {
                    trusted_roots_pem: vec![certificate.pem.clone()],
                })
                .is_ok();
                dto::TrustedCertificateView {
                    valid,
                    reason: (!valid).then_some(dto::CertificateInvalidReason::InvalidPem),
                    id: certificate.id.to_string(),
                    name: certificate.name,
                    imported_at: certificate.imported_at,
                }
            })
            .collect(),
        revision: revision.get(),
    }
}

/// The account when it may be contacted. One imported without a usable
/// address is off until the user sets it up.
async fn active_account(context: &ApiContext, id: String) -> Result<ProviderAccount, ApiError> {
    let account = account(context, id).await?;
    if account.enabled {
        Ok(account)
    } else {
        Err(api_error(
            ApiErrorCode::InvalidInput,
            "the provider account is turned off until it is set up",
        ))
    }
}

pub async fn provider_endpoint(
    context: &ApiContext,
    account_id: &str,
) -> Result<Option<String>, ApiError> {
    Ok(account(context, account_id.to_owned()).await?.endpoint)
}

pub async fn provider_models(
    context: &ApiContext,
    request: dto::ProviderModelsRequest,
) -> Result<Vec<dto::RemoteModelContract>, ApiError> {
    let account = active_account(context, request.account_id).await?;
    super::models::ollama::remote_providers(context)?
        .list_models(&account)
        .await
        .map(|models| {
            models
                .into_iter()
                .map(|model| dto::RemoteModelContract {
                    id: model.id,
                    display_name: model.display_name,
                    description: model.description,
                    context_length: model.context_length,
                    input_modalities: model.input_modalities,
                    output_modalities: model.output_modalities,
                    supported_endpoints: model.supported_endpoints,
                    input_price: model.input_price,
                    cache_read_price: model.cache_read_price,
                    output_price: model.output_price,
                })
                .collect()
        })
        .map_err(request_error)
}

pub async fn provider_model_verify(
    context: &ApiContext,
    request: dto::ProviderModelVerifyRequest,
) -> Result<dto::ProviderModelVerified, ApiError> {
    if request.model.trim().is_empty() {
        return Err(invalid_field("model", "model id is empty"));
    }
    let account = active_account(context, request.account_id).await?;
    let requested = request.model.trim();
    let requested = if account.protocol == lettuce_models::ProviderProtocol::Gemini {
        requested.strip_prefix("models/").unwrap_or(requested)
    } else {
        requested
    };
    let models = super::models::ollama::remote_providers(context)?
        .list_models(&account)
        .await
        .map_err(request_error)?;
    Ok(dto::ProviderModelVerified {
        exists: models.iter().any(|model| {
            model.id == requested
                || (account.protocol == lettuce_models::ProviderProtocol::Gemini
                    && model.id.ends_with(&format!("/{requested}")))
        }),
    })
}

pub(super) fn account_view(
    account: ProviderAccount,
    keys: ProviderCredentialStatus,
) -> Result<dto::ProviderAccountView, ApiError> {
    let mut config = serde_json::to_value(&account.config)
        .map_err(|_| api_error(ApiErrorCode::Internal, "provider config cannot be read"))?;
    remove_secret_references(&mut config);
    Ok(dto::ProviderAccountView {
        id: account.id.to_string(),
        provider_kind: account.provider_kind,
        protocol: crate::generation::provider_runtime::protocol_contract(account.protocol),
        label: account.label,
        base_url: account.endpoint,
        enabled: account.enabled,
        streaming_enabled: account.streaming_enabled,
        allow_invalid_tls: account.allow_invalid_tls,
        api_key_set: keys.api_key_set,
        sprout_api_key_set: keys.sprout_api_key_set,
        config,
        revision: account.revision.get(),
        created_at: account.created_at.get(),
        updated_at: account.updated_at.get(),
    })
}

pub(super) struct ProviderCredentialStatus {
    api_key_set: bool,
    sprout_api_key_set: bool,
}

pub(super) async fn credential_status(
    context: &ApiContext,
    account: &ProviderAccount,
) -> Result<ProviderCredentialStatus, ApiError> {
    let owner = account.secret_owner_id;
    let api_key_set = credential_present(
        context,
        account.api_key_ref,
        SecretPurpose::ProviderApiKey { owner },
    )
    .await?;
    let sprout_api_key_set = match &account.config {
        ProviderConfig::Ollama(config) => {
            credential_present(
                context,
                config.sprout.as_ref().and_then(|sprout| sprout.api_key_ref),
                SecretPurpose::SproutApiKey { owner },
            )
            .await?
        }
        _ => false,
    };
    Ok(ProviderCredentialStatus {
        api_key_set,
        sprout_api_key_set,
    })
}

async fn credential_present(
    context: &ApiContext,
    reference: Option<SecretRef>,
    purpose: SecretPurpose,
) -> Result<bool, ApiError> {
    Ok(match reference {
        Some(reference) => {
            let status = context
                .secret_store()
                .status(&reference, &purpose)
                .await
                .map_err(|_| {
                    api_error(
                        ApiErrorCode::Unavailable,
                        "provider credential status cannot be read",
                    )
                })?;
            match status.state {
                SecretState::Present => true,
                SecretState::Missing => false,
                SecretState::Unavailable { .. } => {
                    return Err(api_error(
                        ApiErrorCode::Unavailable,
                        "provider credential status is unavailable",
                    ));
                }
            }
        }
        None => false,
    })
}

/// An empty object stands for the kind's default configuration, so a client
/// that only names the provider does not have to know the config shape.
pub(in crate::api) fn provider_config(
    kind: &str,
    config: serde_json::Value,
) -> Result<ProviderConfig, serde_json::Error> {
    if config.as_object().is_some_and(serde_json::Map::is_empty) {
        return Ok(default_provider_config(kind));
    }
    serde_json::from_value(config)
}

fn default_provider_config(kind: &str) -> ProviderConfig {
    use lettuce_models::{CustomAuth, CustomProviderConfig, OllamaConfig};
    if kind.eq_ignore_ascii_case("comfyui") {
        ProviderConfig::ComfyUi(lettuce_models::ComfyUiConfig::default())
    } else if kind.eq_ignore_ascii_case("ollama") {
        ProviderConfig::Ollama(OllamaConfig::default())
    } else if kind.eq_ignore_ascii_case("custom") {
        ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/v1/chat/completions".to_owned(),
            auth: CustomAuth::Bearer,
            ..CustomProviderConfig::default()
        })
    } else if kind.eq_ignore_ascii_case("custom-anthropic") {
        ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/v1/messages".to_owned(),
            ..CustomProviderConfig::default()
        })
    } else {
        ProviderConfig::Standard
    }
}

#[cfg(test)]
mod verification_reason_tests {
    #[test]
    fn verification_without_provider_text_has_a_typed_reason() {
        for (status, reason) in [(None, "missing_api_key"), (Some(401), "invalid_api_key")] {
            let error = super::verified(lettuce_providers::KeyVerification {
                valid: false,
                status,
                error: None,
            })
            .expect_err("invalid");
            let details = serde_json::to_value(error.details).expect("details");
            assert_eq!(details["reason"], reason);
            assert_eq!(details["provider_message"], serde_json::Value::Null);
        }
    }
}
