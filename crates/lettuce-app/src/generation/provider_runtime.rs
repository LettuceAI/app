use std::sync::Arc;

use async_trait::async_trait;
use lettuce_contracts::{
    ApiKeyRequirementContract, KeyVerificationContract, PromptCacheRetentionContract,
    PromptCachingSupportContract, ProviderAccountRequest, ProviderCatalogContract,
    ProviderDescriptorContract, ProviderModelsContract, ProviderParameterSupportContract,
    ProviderProtocolContract, ReasoningSupportContract, RemoteModelContract,
};
use lettuce_conversations::{InferenceOutcome, InferencePort, InferenceRequest, PortError};
use lettuce_database::Database;
use lettuce_inference::content_filter::{ContentFilter, PureModeLevel};
use lettuce_inference::pure_mode::{PureModeGuard, PureModeRuntime};
use lettuce_inference::{InferenceRuntime, InferenceRuntimePort};
use lettuce_models::{ModelRepositoryError, ProviderAccountRepository, ProviderProtocol};
use lettuce_network::{JsonClient, JsonClientError, TlsPolicy};
use lettuce_providers::{
    ApiKeyRequirement, PromptCachingSupport, ProviderRequestError, ReasoningSupport,
    RemoteProviders, provider_descriptors,
};
use lettuce_settings::SecretStore;

/// The largest buffered provider reply read into memory. A non-streamed
/// reply can carry base64 images, so the cap is far above the network
/// default while staying under the largest blob the media store accepts.
const MAX_PROVIDER_RESPONSE_BYTES: usize = 512 * 1024 * 1024;
const _: () = assert!(MAX_PROVIDER_RESPONSE_BYTES as u64 <= lettuce_media::MAX_MEDIA_BLOB_BYTES);

/// Application-facing provider operations. It owns one configured HTTP client
/// and loads provider accounts through the typed repository boundary.
pub struct ProviderRuntime<S: ?Sized> {
    database: Arc<Database>,
    inference_runtime: Arc<InferenceRuntime>,
    pure_mode: Arc<PureModeGuard>,
    exchanges: Arc<super::exchange_log::ExchangeLog>,
    remote: RemoteProviders<S>,
    pub(crate) network: Arc<JsonClient>,
}

impl<S: ?Sized> std::fmt::Debug for ProviderRuntime<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ProviderRuntime")
    }
}

impl<S: SecretStore + ?Sized> ProviderRuntime<S> {
    pub fn new(
        database: Arc<Database>,
        secret_store: Arc<S>,
        tls_policy: &TlsPolicy,
    ) -> Result<Self, ProviderRuntimeInitializationError> {
        Self::with_inference_runtime(
            database,
            secret_store,
            tls_policy,
            Arc::new(InferenceRuntime::default()),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            None,
        )
    }

    pub(crate) fn with_inference_runtime(
        database: Arc<Database>,
        secret_store: Arc<S>,
        tls_policy: &TlsPolicy,
        inference_runtime: Arc<InferenceRuntime>,
        #[cfg(not(any(target_os = "android", target_os = "ios")))] local_llama: Option<
            lettuce_providers::LocalLlama,
        >,
    ) -> Result<Self, ProviderRuntimeInitializationError> {
        let network = Arc::new(
            JsonClient::with_tls(tls_policy)
                .map_err(ProviderRuntimeInitializationError::Network)?
                .with_max_response_bytes(MAX_PROVIDER_RESPONSE_BYTES),
        );
        let pure_mode = Arc::new(PureModeGuard::new(Arc::new(ContentFilter::new(
            PureModeLevel::Standard,
        ))));
        let runtime_port: Arc<dyn InferenceRuntimePort> = Arc::new(PureModeRuntime::new(
            inference_runtime.clone(),
            Arc::clone(&pure_mode),
        ));
        let remote = RemoteProviders::with_runtime_and_replay(
            secret_store,
            network.clone(),
            runtime_port,
            Some(database.clone()),
        );
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let remote = match local_llama {
            Some(local_llama) => remote.with_local_llama(local_llama),
            None => remote,
        };
        Ok(Self {
            database: database.clone(),
            inference_runtime,
            pure_mode,
            exchanges: Arc::default(),
            remote,
            network,
        })
    }

    /// Reads attachments that requests inline (llama.cpp vision).
    #[must_use]
    pub fn with_media_source(
        mut self,
        media: Arc<dyn lettuce_providers::ProviderMediaSource>,
    ) -> Self {
        self.remote = self.remote.with_media_source(media);
        self
    }

    #[must_use]
    pub(crate) fn with_exchange_log(
        mut self,
        exchanges: Arc<super::exchange_log::ExchangeLog>,
    ) -> Self {
        self.exchanges = exchanges;
        self
    }

    /// The Pure mode filter every provider answer passes; its hit log is
    /// what the security page lists.
    #[must_use]
    pub fn content_filter(&self) -> Arc<ContentFilter> {
        Arc::clone(self.pure_mode.filter())
    }

    /// Runtime registry used by generation flows to attach a bounded stream
    /// consumer or cancellation token before calling the inference port.
    #[must_use]
    pub fn inference_runtime(&self) -> Arc<InferenceRuntime> {
        Arc::clone(&self.inference_runtime)
    }

    #[must_use]
    pub fn catalog(&self) -> ProviderCatalogContract {
        provider_catalog_contract()
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn list_models(
        &self,
        request: ProviderAccountRequest,
    ) -> Result<ProviderModelsContract, ProviderRuntimeError> {
        let account = self.account(request.provider_account_id)?;
        let models = self
            .remote
            .list_models(&account)
            .await
            .map_err(ProviderRuntimeError::Provider)?
            .into_iter()
            .map(|model| RemoteModelContract {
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
            .collect();
        Ok(ProviderModelsContract {
            provider_account_id: request.provider_account_id,
            models,
        })
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn verify_api_key(
        &self,
        request: ProviderAccountRequest,
    ) -> Result<KeyVerificationContract, ProviderRuntimeError> {
        let account = self.account(request.provider_account_id)?;
        let verification = self
            .remote
            .verify_api_key(&account)
            .await
            .map_err(ProviderRuntimeError::Provider)?;
        Ok(KeyVerificationContract {
            provider_account_id: request.provider_account_id,
            valid: verification.valid,
            status: verification.status,
            error: verification.error,
        })
    }

    fn account(
        &self,
        id: lettuce_types::ProviderAccountId,
    ) -> Result<lettuce_models::ProviderAccount, ProviderRuntimeError> {
        ProviderAccountRepository::get(self.database.as_ref(), id)
            .map_err(ProviderRuntimeError::Storage)?
            .ok_or(ProviderRuntimeError::AccountNotFound)
    }
}

#[async_trait]
impl<S: SecretStore + ?Sized> InferencePort for ProviderRuntime<S> {
    async fn run(&self, request: InferenceRequest) -> Result<InferenceOutcome, PortError> {
        let started = std::time::Instant::now();
        let turn_id = request.turn_id;
        log_model_call(&request);
        let result = self.run_filtered(request).await;
        log_model_result(turn_id, started.elapsed(), &result);
        result
    }
}

impl<S: SecretStore + ?Sized> ProviderRuntime<S> {
    async fn run_filtered(&self, request: InferenceRequest) -> Result<InferenceOutcome, PortError> {
        let state = self.database.settings_filter_state();
        let level = pure_mode_settings(state.clone().map(|(_, _, mode)| mode))?;
        let (generation, developer_mode, _) = state.map_err(|_| PortError::Unavailable)?;
        self.pure_mode
            .filter()
            .apply_settings(generation, developer_mode, level)
            .map_err(|_| PortError::Unavailable)?;
        let sink = request.stream_sink;
        let result = if developer_mode {
            let recorder = self.exchanges.start(request.attempt_id);
            lettuce_network::record_exchanges(recorder, self.remote.run(request)).await
        } else {
            self.exchanges.clear();
            self.remote.run(request).await
        };
        self.pure_mode.settle(sink, result)
    }
}

/// What is asked of which model, without any message text.
fn log_model_call(request: &InferenceRequest) {
    let profile = &request.profile.chat_profile;
    tracing::info!(
        turn_id = %request.turn_id,
        operation = ?request.operation,
        provider = profile.provider_kind,
        model = if profile.llama_cpp.is_some() {
            &profile.model_display_name
        } else {
            &profile.external_model_id
        },
        messages = request.context.messages.len(),
        tools = request.tools.as_ref().map_or(0, |tools| tools.definitions.len()),
        streaming = request.stream_sink.is_some(),
        has_key = profile.api_key_ref.is_some(),
        custom_url = profile.endpoint.is_some(),
        "model call started"
    );
    let budget = &request.context.budget;
    let sources = &request.context.attributions;
    let used = sources.used_sources.as_ref();
    tracing::debug!(
        turn_id = %request.turn_id,
        selected_messages = budget.selected_messages,
        omitted_messages = budget.omitted_messages,
        estimated_tokens = budget.estimated_input_tokens,
        truncated = budget.truncated,
        prompt_entries = sources
            .prompt
            .as_ref()
            .map_or(0, |prompt| prompt.selected_entry_ids.len()),
        lorebooks = sources.lorebooks.len(),
        lorebook_entries = used.map_or(0, |used| used.lorebook_entries.len()),
        memories = used.map_or(0, |used| used.memories.len()),
        memory_summary = used.is_some_and(|used| used.memory_summary.is_some()),
        sections = ?sources.sections.as_ref().map(|sections| {
            sections
                .iter()
                .map(|section| (section.kind, section.estimated_tokens))
                .collect::<Vec<_>>()
        }),
        "model call context"
    );
    tracing::debug!(
        turn_id = %request.turn_id,
        parameters = ?profile.parameters,
        "model call parameters"
    );
}

fn log_model_result(
    turn_id: lettuce_types::GenerationTurnId,
    elapsed: std::time::Duration,
    result: &Result<InferenceOutcome, PortError>,
) {
    let elapsed_ms = elapsed.as_millis();
    match result {
        Ok(outcome) => {
            let usage = outcome.usage.as_ref();
            tracing::info!(
                %turn_id,
                elapsed_ms,
                finish_reason = ?outcome.finish_reason,
                input_tokens = usage.map(|usage| usage.input_tokens),
                cached_tokens = usage.and_then(|usage| usage.cached_input_tokens),
                output_tokens = usage.map(|usage| usage.output_tokens),
                reasoning_tokens = usage.and_then(|usage| usage.reasoning_tokens),
                provider_reason = outcome.provider_finish_reason,
                request_id = outcome.provider_request_id,
                tool_calls = ?outcome
                    .candidates
                    .iter()
                    .flat_map(|candidate| &candidate.tool_calls)
                    .map(|call| call.name.as_str())
                    .collect::<Vec<_>>(),
                warnings = ?outcome.warning_codes,
                "model call finished"
            );
        }
        Err(PortError::Cancelled) => {
            tracing::info!(%turn_id, elapsed_ms, "model call cancelled");
        }
        Err(error) => tracing::warn!(%turn_id, elapsed_ms, %error, "model call failed"),
    }
}

fn pure_mode_settings(
    stored: Result<lettuce_settings::PureMode, lettuce_settings::GlobalSettingsStoreError>,
) -> Result<PureModeLevel, PortError> {
    let stored = stored.map_err(|error| match error {
        lettuce_settings::GlobalSettingsStoreError::InvalidData { .. } => PortError::Rejected,
        _ => PortError::Unavailable,
    })?;
    Ok(pure_mode_level(stored))
}

pub(crate) fn pure_mode_level(mode: lettuce_settings::PureMode) -> PureModeLevel {
    match mode {
        lettuce_settings::PureMode::Off => PureModeLevel::Off,
        lettuce_settings::PureMode::Low => PureModeLevel::Low,
        lettuce_settings::PureMode::Strict => PureModeLevel::Strict,
        lettuce_settings::PureMode::Standard => PureModeLevel::Standard,
    }
}

pub(crate) fn protocol_contract(protocol: ProviderProtocol) -> ProviderProtocolContract {
    match protocol {
        ProviderProtocol::OpenAiCompatible => ProviderProtocolContract::OpenAiCompatible,
        ProviderProtocol::Anthropic => ProviderProtocolContract::Anthropic,
        ProviderProtocol::Gemini => ProviderProtocolContract::Gemini,
        ProviderProtocol::Ollama => ProviderProtocolContract::Ollama,
        ProviderProtocol::LlamaCpp => ProviderProtocolContract::LlamaCpp,
        ProviderProtocol::StableDiffusion => ProviderProtocolContract::StableDiffusion,
    }
}

pub(crate) fn provider_catalog_contract() -> ProviderCatalogContract {
    ProviderCatalogContract {
        providers: provider_descriptors()
            .iter()
            .map(|descriptor| ProviderDescriptorContract {
                kind: descriptor.kind.to_owned(),
                display_name: descriptor.display_name.to_owned(),
                protocol: protocol_contract(descriptor.protocol),
                aliases: descriptor
                    .aliases
                    .iter()
                    .map(|alias| (*alias).to_owned())
                    .collect(),
                default_endpoint: descriptor.default_endpoint.map(str::to_owned),
                endpoint_editable: descriptor.endpoint_editable,
                api_key: match descriptor.api_key {
                    ApiKeyRequirement::Required => ApiKeyRequirementContract::Required,
                    ApiKeyRequirement::Optional => ApiKeyRequirementContract::Optional,
                    ApiKeyRequirement::NotUsed => ApiKeyRequirementContract::NotUsed,
                },
                auth_header: descriptor.auth_header.to_owned(),
                streaming: descriptor.streaming,
                tools: descriptor.supports_tools(),
                structured_output: descriptor.supports_structured_output(),
                signed_tool_replay: descriptor.supports_signed_tool_replay(),
                reasoning_with_tools: descriptor.supports_reasoning_with_tools(),
                lists_models: descriptor.lists_models,
                verifies_key: descriptor.verifies_key,
                reasoning: match descriptor.reasoning {
                    ReasoningSupport::None => ReasoningSupportContract::None,
                    ReasoningSupport::Effort => ReasoningSupportContract::Effort,
                    ReasoningSupport::BudgetOnly => ReasoningSupportContract::BudgetOnly,
                    ReasoningSupport::Dynamic => ReasoningSupportContract::Dynamic,
                },
                prompt_caching: match descriptor.prompt_caching {
                    PromptCachingSupport::None => PromptCachingSupportContract::None,
                    PromptCachingSupport::Automatic => PromptCachingSupportContract::Automatic,
                    PromptCachingSupport::CacheControl
                    | PromptCachingSupport::ExplicitResource
                    | PromptCachingSupport::RequestRetention => {
                        PromptCachingSupportContract::Supported
                    }
                },
                prompt_cache_retentions: descriptor
                    .prompt_caching
                    .retentions()
                    .iter()
                    .map(|retention| match retention {
                        lettuce_models::PromptCacheRetention::InMemory => {
                            PromptCacheRetentionContract::InMemory
                        }
                        lettuce_models::PromptCacheRetention::FiveMinutes => {
                            PromptCacheRetentionContract::FiveMinutes
                        }
                        lettuce_models::PromptCacheRetention::OneHour => {
                            PromptCacheRetentionContract::OneHour
                        }
                        lettuce_models::PromptCacheRetention::TwentyFourHours => {
                            PromptCacheRetentionContract::TwentyFourHours
                        }
                    })
                    .collect(),
                parameters: ProviderParameterSupportContract {
                    temperature: descriptor.parameters.temperature,
                    top_p: descriptor.parameters.top_p,
                    max_output_tokens: descriptor.parameters.max_output_tokens,
                    context_length: descriptor.parameters.context_length,
                    frequency_penalty: descriptor.parameters.frequency_penalty,
                    presence_penalty: descriptor.parameters.presence_penalty,
                    top_k: descriptor.parameters.top_k,
                    reasoning_budget: descriptor.parameters.reasoning_budget,
                },
                extra_body_keys: descriptor
                    .extra_body_keys
                    .iter()
                    .map(|key| (*key).to_owned())
                    .collect(),
            })
            .collect(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderRuntimeInitializationError {
    #[error("provider HTTP client initialization failed")]
    Network(#[source] JsonClientError),
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderRuntimeError {
    #[error("provider account was not found")]
    AccountNotFound,
    #[error("provider account storage failed")]
    Storage(#[source] ModelRepositoryError),
    #[error("provider request failed")]
    Provider(#[source] ProviderRequestError),
}

#[cfg(test)]
mod tests {
    #[test]
    fn slice_7c_unreadable_pure_mode_is_typed() {
        assert_eq!(
            super::pure_mode_settings(Err(lettuce_settings::GlobalSettingsStoreError::Storage {
                reason: "simulated failure".to_owned()
            })),
            Err(lettuce_conversations::PortError::Unavailable)
        );
        assert_eq!(
            super::pure_mode_settings(Err(
                lettuce_settings::GlobalSettingsStoreError::InvalidData {
                    reason: "simulated failure".to_owned()
                }
            )),
            Err(lettuce_conversations::PortError::Rejected)
        );
    }

    use super::*;
    use lettuce_models::{ProviderAccount, ProviderConfig};
    use lettuce_settings::{InMemorySecretStore, SecretOwnerId};
    use lettuce_types::{ProviderAccountId, Revision, TimestampMillis};

    fn runtime() -> ProviderRuntime<InMemorySecretStore> {
        ProviderRuntime::new(
            Arc::new(Database::open_in_memory().expect("database")),
            Arc::new(InMemorySecretStore::new()),
            &TlsPolicy::default(),
        )
        .expect("runtime")
    }

    #[test]
    fn catalog_is_complete_and_transport_owned() {
        let catalog = runtime().catalog();
        assert_eq!(catalog.providers.len(), 27);
        let openrouter = catalog
            .providers
            .iter()
            .find(|provider| provider.kind == "openrouter")
            .expect("openrouter");
        assert_eq!(
            openrouter.protocol,
            ProviderProtocolContract::OpenAiCompatible
        );
        assert!(openrouter.parameters.context_length);
        assert!(openrouter.tools);
        assert!(!openrouter.structured_output);
        assert!(!openrouter.signed_tool_replay);
        assert!(openrouter.reasoning_with_tools);
        assert!(openrouter.extra_body_keys.contains(&"provider".to_owned()));
        assert_eq!(
            openrouter.prompt_cache_retentions,
            vec![
                PromptCacheRetentionContract::FiveMinutes,
                PromptCacheRetentionContract::OneHour,
            ]
        );
        let gemini = catalog
            .providers
            .iter()
            .find(|provider| provider.kind == "gemini")
            .expect("gemini");
        assert_eq!(
            gemini.prompt_cache_retentions,
            vec![
                PromptCacheRetentionContract::FiveMinutes,
                PromptCacheRetentionContract::OneHour,
            ]
        );
        assert!(gemini.tools);
        assert!(gemini.reasoning_with_tools);
        assert!(gemini.signed_tool_replay);
        let anthropic = catalog
            .providers
            .iter()
            .find(|provider| provider.kind == "anthropic")
            .expect("anthropic");
        assert!(anthropic.tools);
        assert!(anthropic.reasoning_with_tools);
        assert!(anthropic.signed_tool_replay);
        let ollama = catalog
            .providers
            .iter()
            .find(|provider| provider.kind == "ollama")
            .expect("ollama");
        assert!(ollama.tools);
        assert!(!ollama.reasoning_with_tools);
        assert!(
            catalog
                .providers
                .iter()
                .all(|provider| !provider.structured_output)
        );
        assert!(
            catalog
                .providers
                .iter()
                .filter(|provider| provider.signed_tool_replay)
                .all(|provider| matches!(
                    provider.protocol,
                    ProviderProtocolContract::Anthropic | ProviderProtocolContract::Gemini
                ))
        );
        assert!(catalog.providers.iter().all(|provider| {
            !provider
                .extra_body_keys
                .contains(&"promptCachingTtl".to_owned())
        }));
        assert!(
            catalog
                .providers
                .iter()
                .all(|provider| provider.kind != "lettuce-engine")
        );
    }

    #[tokio::test]
    async fn account_operations_resolve_through_the_database() {
        let runtime = runtime();
        let missing = ProviderAccountRequest {
            provider_account_id: ProviderAccountId::new(),
        };
        assert!(matches!(
            runtime.verify_api_key(missing).await,
            Err(ProviderRuntimeError::AccountNotFound)
        ));

        let id = ProviderAccountId::new();
        ProviderAccountRepository::upsert(
            runtime.database.as_ref(),
            ProviderAccount {
                id,
                secret_owner_id: SecretOwnerId::new(),
                provider_kind: "intenserp".into(),
                protocol: ProviderProtocol::OpenAiCompatible,
                label: "IntenseRP".into(),
                endpoint: Some("http://127.0.0.1:7777/v1".into()),
                enabled: true,
                streaming_enabled: true,
                allow_invalid_tls: false,
                api_key_ref: None,
                secret_headers: Vec::new(),
                config: ProviderConfig::Standard,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            None,
        )
        .expect("account");

        let verification = runtime
            .verify_api_key(ProviderAccountRequest {
                provider_account_id: id,
            })
            .await
            .expect("verification");
        assert!(!verification.valid);
        assert_eq!(verification.status, None);
    }
}
