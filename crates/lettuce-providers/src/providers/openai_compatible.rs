use std::{borrow::Cow, collections::HashSet};

use lettuce_conversations::{
    FinishReason, InferenceCandidate, InferenceOutcome, InferenceRequest, InferenceUsage,
    InferenceWarningCode, MessagePart, MessageRole, ProposedToolCall, ProviderContextPart,
    ProviderNeutralContext, ToolChoice, ToolRequest,
};
use lettuce_inference::InferenceRuntimePort;
use lettuce_models::{
    CapabilityStatus, PromptCacheRetention, PromptCaching, ProviderAccount, ProviderConfig,
    ReasoningEffort, ReasoningMode, ResolvedChatParameters, ResolvedChatProfile,
};
use lettuce_network::{JsonClient, JsonResponse, JsonStaticHeader, MAX_REQUEST_BYTES};
use lettuce_settings::SecretStore;
use serde::{Deserialize, Serialize};

pub(crate) use crate::common::{ACCEPT_ONLY, AdapterError, AuthPlan, NO_HEADERS, STANDARD_HEADERS};
use crate::common::{
    Credentials, RemoteModel, decode_json, generation_policy, load_auth, load_secret_headers,
    max_output_tokens, parse_openai_model_list, skip_image_data,
    validate_common_request_with_tools, validate_prompt_caching, validate_supported_reasoning,
};
use crate::descriptor::ProviderDescriptor;

const VERSIONED_CHAT_PATH: &str = "/v1/chat/completions";
const CHAT_PATH: &str = "/chat/completions";

/// One OpenAI-envelope provider policy. Every method has the standard
/// behavior as its default; a provider overrides what differs for it and may
/// delegate to another provider's implementation (`OpenAi.chat_path(...)`
/// and so on).
pub(crate) trait OpenAiWireProvider: Sync {
    fn descriptor(&self) -> &'static ProviderDescriptor;

    fn accepts(&self, config: &ProviderConfig) -> bool {
        matches!(config, ProviderConfig::Standard)
    }

    fn default_endpoint(&self) -> Option<&'static str> {
        self.descriptor().default_endpoint
    }

    fn normalize_endpoint<'a>(&self, endpoint: &'a str) -> Cow<'a, str> {
        Cow::Borrowed(endpoint)
    }

    fn chat_path(
        &self,
        endpoint: &str,
        _config: &ProviderConfig,
    ) -> Result<Cow<'static, str>, AdapterError> {
        Ok(Cow::Borrowed(versioned_chat_path(endpoint)))
    }

    fn models_path(&self, endpoint: &str, _config: &ProviderConfig) -> Option<Cow<'static, str>> {
        Some(Cow::Borrowed(
            if endpoint.trim_end_matches('/').ends_with("/v1") {
                "/models"
            } else {
                "/v1/models"
            },
        ))
    }

    fn parse_models(
        &self,
        payload: &serde_json::Value,
        _config: &ProviderConfig,
    ) -> Vec<RemoteModel> {
        parse_openai_model_list(payload)
    }

    fn role(&self, role: MessageRole, _config: &ProviderConfig) -> Option<Cow<'static, str>> {
        standard_role(role).map(Cow::Borrowed)
    }

    fn merges_same_role(&self, _config: &ProviderConfig) -> bool {
        false
    }

    fn auth(&self, _config: &ProviderConfig) -> Result<AuthPlan, AdapterError> {
        Ok(AuthPlan::Bearer)
    }

    fn static_headers(&self) -> &'static [JsonStaticHeader] {
        &STANDARD_HEADERS
    }

    fn validate_parameters(&self, parameters: &ResolvedChatParameters) -> Result<(), AdapterError> {
        validate_supported_reasoning(parameters)?;
        validate_prompt_caching(self.descriptor().prompt_caching, parameters)
    }

    fn reasoning_policy(&self) -> ReasoningWirePolicy;

    fn wire_parameters(&self, parameters: &ResolvedChatParameters) -> WireParameters {
        standard_parameters(parameters)
    }

    fn extend_body(
        &self,
        _parameters: &ResolvedChatParameters,
        _body: &mut serde_json::Map<String, serde_json::Value>,
    ) {
    }

    fn extend_config_body(
        &self,
        _config: &ProviderConfig,
        _parameters: &ResolvedChatParameters,
        _body: &mut serde_json::Map<String, serde_json::Value>,
    ) {
    }

    fn includes_stream_usage(&self) -> bool {
        false
    }

    fn supports_streaming(&self, _config: &ProviderConfig) -> bool {
        self.descriptor().streaming
    }

    fn tool_choice(
        &self,
        choice: &ToolChoice,
        _config: &ProviderConfig,
    ) -> Result<Option<serde_json::Value>, AdapterError> {
        Ok(Some(standard_tool_choice(choice)))
    }
}

pub(crate) fn versioned_chat_path(endpoint: &str) -> &'static str {
    if endpoint.trim_end_matches('/').ends_with("/v1") {
        CHAT_PATH
    } else {
        VERSIONED_CHAT_PATH
    }
}

pub(crate) fn standard_role(role: MessageRole) -> Option<&'static str> {
    match role {
        MessageRole::System | MessageRole::Scene => Some("system"),
        MessageRole::User => Some("user"),
        MessageRole::Assistant => Some("assistant"),
    }
}

pub(crate) fn standard_parameters(parameters: &ResolvedChatParameters) -> WireParameters {
    WireParameters {
        temperature: parameters.temperature,
        top_p: parameters.top_p,
        max_tokens: Some(max_output_tokens(parameters)),
        context_length: parameters.context_length,
        frequency_penalty: parameters.frequency_penalty,
        presence_penalty: parameters.presence_penalty,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReasoningWirePolicy {
    /// Mistral: reasoning settings are ignored and the budget is not added to
    /// the output cap.
    Ignored,
    /// Custom OpenAI-format providers: a `reasoning` object with the effort
    /// and budget, the output cap unchanged.
    ReasoningObject,
    /// LM Studio: `max_completion_tokens`, the effort and a `reasoning`
    /// object.
    MaxCompletionTokensAndReasoningObject,
    MaxCompletionTokens,
    MaxTokens,
    OpenRouter,
    EnableThinking,
    Zai,
}

pub(crate) async fn run<S: SecretStore + ?Sized>(
    provider: &dyn OpenAiWireProvider,
    secret_store: &S,
    network: &JsonClient,
    runtime: &dyn InferenceRuntimePort,
    media: Option<std::sync::Arc<dyn crate::media::ProviderMediaSource>>,
    mut request: InferenceRequest,
) -> Result<InferenceOutcome, AdapterError> {
    validate_common_request_with_tools(&request)?;
    crate::common::normalize_prompt_caching(
        provider.descriptor().prompt_caching,
        &mut request.profile.chat_profile.parameters,
    );
    let profile = &request.profile.chat_profile;
    let config = &profile.provider_config;
    if !provider.accepts(config) {
        return Err(AdapterError::rejected());
    }
    provider.validate_parameters(&profile.parameters)?;
    if request.tools.is_some() && profile.capabilities.tools == CapabilityStatus::Unsupported {
        return Err(AdapterError::rejected());
    }
    let endpoint = profile
        .endpoint
        .as_deref()
        .or_else(|| provider.default_endpoint())
        .ok_or_else(|| AdapterError::rejected())?;
    let endpoint = provider.normalize_endpoint(endpoint);
    let path = provider.chat_path(&endpoint, config)?;
    let (endpoint, path) = crate::common::request_target(endpoint, path);
    let attachments = crate::media::load_attachments(&request, media).await?;
    let mut messages = wire_messages(
        &request.context,
        provider,
        config,
        &attachments,
        crate::media::allowed_inputs(&request),
    )?;
    if provider.merges_same_role(config) {
        messages = merge_same_role(messages);
    }
    let streaming = request.stream_sink.is_some()
        && profile.streaming_enabled
        && provider.supports_streaming(config);
    let body = encode_request(
        provider,
        profile,
        config,
        messages,
        request.tools.as_ref(),
        streaming,
    )?;
    let credentials = Credentials::from(profile);
    let auth = load_auth(provider.auth(config)?, secret_store, &credentials).await?;
    let secret_headers = load_secret_headers(secret_store, &credentials).await?;
    let outcome = if streaming {
        let response =
            crate::streaming::streaming::await_cancelable(runtime, request.cancellation, async {
                network
                    .post_json_stream(
                        &endpoint,
                        &path,
                        body,
                        provider.static_headers(),
                        auth,
                        secret_headers,
                        generation_policy(&credentials),
                    )
                    .await
                    .map_err(Into::into)
            })
            .await?;
        crate::streaming::streaming::consume_stream(
            response,
            crate::streaming::stream_framing::StreamFormat::Sse,
            crate::streaming::stream_normalize::StreamProtocol::OpenAi,
            runtime,
            &request,
        )
        .await?
    } else {
        let response =
            crate::streaming::streaming::await_cancelable(runtime, request.cancellation, async {
                network
                    .post_json(
                        &endpoint,
                        &path,
                        body,
                        provider.static_headers(),
                        auth,
                        secret_headers,
                        generation_policy(&credentials),
                    )
                    .await
                    .map_err(Into::into)
            })
            .await?;
        parse_response(response)?
    };
    validate_tool_outcome(&request, outcome)
}

fn validate_tool_outcome(
    request: &InferenceRequest,
    outcome: InferenceOutcome,
) -> Result<InferenceOutcome, AdapterError> {
    outcome
        .validate()
        .map_err(|_| AdapterError::MalformedResponse)?;
    let calls = outcome
        .candidates
        .iter()
        .flat_map(|candidate| candidate.tool_calls.iter())
        .collect::<Vec<_>>();
    let Some(tools) = &request.tools else {
        return if calls.is_empty() {
            Ok(outcome)
        } else {
            Err(AdapterError::MalformedResponse)
        };
    };
    if request.profile.tool_policy == lettuce_conversations::ToolPolicy::Required
        && calls.is_empty()
    {
        return Err(AdapterError::MalformedResponse);
    }
    for call in calls {
        if !tools
            .definitions
            .iter()
            .any(|definition| definition.name == call.name)
            || matches!(&tools.choice, ToolChoice::Named { name } if *name != call.name)
        {
            return Err(AdapterError::MalformedResponse);
        }
    }
    Ok(outcome)
}

pub(crate) async fn list_models<S: SecretStore + ?Sized>(
    provider: &dyn OpenAiWireProvider,
    secret_store: &S,
    network: &JsonClient,
    account: &ProviderAccount,
) -> Result<Vec<RemoteModel>, AdapterError> {
    if !provider.accepts(&account.config) {
        return Err(AdapterError::rejected());
    }
    if !provider.descriptor().lists_models {
        return Ok(Vec::new());
    }
    let endpoint = account
        .endpoint
        .as_deref()
        .or_else(|| provider.default_endpoint())
        .ok_or_else(|| AdapterError::rejected())?;
    let endpoint = provider.normalize_endpoint(endpoint);
    let path = provider
        .models_path(&endpoint, &account.config)
        .ok_or_else(|| AdapterError::rejected())?;
    let (endpoint, path) = crate::common::request_target(endpoint, path);
    let credentials = Credentials::from(account);
    let auth = load_auth(provider.auth(&account.config)?, secret_store, &credentials).await?;
    let secret_headers = load_secret_headers(secret_store, &credentials).await?;
    let response = network
        .get_json(
            &endpoint,
            &path,
            provider.static_headers(),
            auth,
            secret_headers,
            generation_policy(&credentials),
        )
        .await?;
    let payload = decode_json(&response)?;
    if let lettuce_models::ProviderConfig::Custom(config) = &account.config {
        return crate::common::parse_custom_listing(&config.model_list, &payload);
    }
    Ok(provider.parse_models(&payload, &account.config))
}

fn wire_messages(
    context: &ProviderNeutralContext,
    provider: &dyn OpenAiWireProvider,
    config: &ProviderConfig,
    attachments: &crate::media::Attachments,
    allowed_inputs: (bool, bool),
) -> Result<Vec<WireMessage>, AdapterError> {
    let mut messages = Vec::new();
    for message in &context.messages {
        let results = message
            .parts
            .iter()
            .filter_map(|part| match part {
                ProviderContextPart::ToolResult(result) => Some(result),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !results.is_empty() {
            if results.len() != message.parts.len() || message.role != MessageRole::User {
                return Err(AdapterError::rejected());
            }
            for result in results {
                let provider_call_id = result
                    .provider_call_id
                    .as_deref()
                    .ok_or_else(|| AdapterError::rejected())?;
                messages.push(WireMessage {
                    role: Cow::Borrowed("tool"),
                    content: Some(
                        serde_json::to_string(&result.output.value)
                            .map_err(|_| AdapterError::rejected())?,
                    ),
                    tool_calls: Vec::new(),
                    tool_call_id: Some(provider_call_id.to_owned()),
                    cache_control: None,
                    parts: None,
                });
            }
            continue;
        }
        let role = provider
            .role(message.role, config)
            .ok_or_else(|| AdapterError::rejected())?;
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        for part in &message.parts {
            match part {
                ProviderContextPart::Text { text } => content.push_str(text),
                ProviderContextPart::ToolCall(call) => {
                    if message.role != MessageRole::Assistant {
                        return Err(AdapterError::rejected());
                    }
                    tool_calls.push(WireToolCall {
                        id: call
                            .provider_call_id
                            .clone()
                            .ok_or_else(|| AdapterError::rejected())?,
                        kind: "function",
                        function: WireFunctionCall {
                            name: call.name.clone(),
                            arguments: call.raw_arguments.clone().unwrap_or(
                                serde_json::to_string(&call.arguments)
                                    .map_err(|_| AdapterError::rejected())?,
                            ),
                        },
                    });
                }
                ProviderContextPart::MediaAsset { .. } => {}
                ProviderContextPart::ToolResult(_) => return Err(AdapterError::rejected()),
            }
        }
        let media = crate::media::message_attachments(message, attachments, allowed_inputs);
        let parts = (!media.is_empty())
            .then(|| crate::media::openai_content_parts(&content, &media, allowed_inputs));
        messages.push(WireMessage {
            role,
            content: if tool_calls.is_empty() || !content.is_empty() {
                Some(content)
            } else {
                None
            },
            tool_calls,
            tool_call_id: None,
            cache_control: None,
            parts,
        });
    }
    Ok(messages)
}

fn merge_same_role(messages: Vec<WireMessage>) -> Vec<WireMessage> {
    let mut merged: Vec<WireMessage> = Vec::with_capacity(messages.len());
    for message in messages {
        match merged.last_mut() {
            Some(last)
                if last.role == message.role
                    && last.tool_calls.is_empty()
                    && message.tool_calls.is_empty()
                    && last.tool_call_id.is_none()
                    && message.tool_call_id.is_none()
                    && last.parts.is_none()
                    && message.parts.is_none() =>
            {
                let last_content = last.content.get_or_insert_default();
                if !last_content.is_empty() {
                    last_content.push_str("\n\n");
                }
                last_content.push_str(message.content.as_deref().unwrap_or_default());
            }
            _ => merged.push(message),
        }
    }
    merged
}

fn standard_tool_choice(choice: &ToolChoice) -> serde_json::Value {
    match choice {
        ToolChoice::Auto => serde_json::Value::String("auto".to_owned()),
        ToolChoice::Required => serde_json::Value::String("required".to_owned()),
        ToolChoice::Named { name } => serde_json::json!({
            "type": "function",
            "function": { "name": name }
        }),
    }
}

fn encode_request(
    provider: &dyn OpenAiWireProvider,
    profile: &ResolvedChatProfile,
    config: &ProviderConfig,
    mut messages: Vec<WireMessage>,
    tools: Option<&ToolRequest>,
    streaming: bool,
) -> Result<Vec<u8>, AdapterError> {
    if provider.descriptor().prompt_caching == crate::descriptor::PromptCachingSupport::CacheControl
    {
        apply_cache_control(&profile.parameters, &mut messages);
    }
    let parameters = provider.wire_parameters(&profile.parameters);
    let request = OpenAiRequest {
        model: profile.external_model_id.clone(),
        messages,
        stream: streaming,
        stream_options: (streaming && provider.includes_stream_usage()).then_some(StreamOptions {
            include_usage: true,
        }),
        temperature: parameters.temperature,
        top_p: parameters.top_p,
        max_tokens: parameters.max_tokens,
        context_length: parameters.context_length,
        frequency_penalty: parameters.frequency_penalty,
        presence_penalty: parameters.presence_penalty,
        tools: tools.map(|request| {
            request
                .definitions
                .iter()
                .map(|definition| WireToolDefinition {
                    kind: "function",
                    function: WireFunctionDefinition {
                        name: definition.name.clone(),
                        description: definition.description.clone(),
                        parameters: definition.parameters.clone(),
                    },
                })
                .collect()
        }),
        tool_choice: tools
            .map(|request| provider.tool_choice(&request.choice, config))
            .transpose()?
            .flatten(),
    };
    let mut value = serde_json::to_value(&request).map_err(|_| AdapterError::rejected())?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| AdapterError::rejected())?;
    if tools.is_some()
        && provider.descriptor().prompt_caching
            == crate::descriptor::PromptCachingSupport::CacheControl
    {
        apply_tool_cache_control(&profile.parameters, object);
    }
    apply_reasoning(provider.reasoning_policy(), &profile.parameters, object)?;
    provider.extend_body(&profile.parameters, object);
    provider.extend_config_body(config, &profile.parameters, object);
    let body = serde_json::to_vec(&value).map_err(|_| AdapterError::rejected())?;
    if body.len() > MAX_REQUEST_BYTES {
        return Err(AdapterError::rejected());
    }
    Ok(body)
}

fn apply_tool_cache_control(
    parameters: &ResolvedChatParameters,
    body: &mut serde_json::Map<String, serde_json::Value>,
) {
    let Some(PromptCaching::Enabled { retention }) = parameters.prompt_caching else {
        return;
    };
    let Some(last_tool) = body
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
        .and_then(|tools| tools.last_mut())
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    let mut control = serde_json::Map::from_iter([(
        "type".to_owned(),
        serde_json::Value::String("ephemeral".to_owned()),
    )]);
    if retention == PromptCacheRetention::OneHour {
        control.insert("ttl".to_owned(), "1h".into());
    }
    last_tool.insert("cache_control".to_owned(), control.into());
}

fn apply_reasoning(
    policy: ReasoningWirePolicy,
    parameters: &ResolvedChatParameters,
    body: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<(), AdapterError> {
    let enabled = parameters.reasoning_mode == Some(ReasoningMode::Enabled);
    let total = parameters.total_completion_allowance.map_or_else(
        || {
            max_output_tokens(parameters)
                .checked_add(parameters.reasoning_budget_tokens.unwrap_or(0))
                .ok_or_else(|| AdapterError::rejected())
        },
        Ok,
    )?;
    if !enabled {
        match policy {
            ReasoningWirePolicy::Ignored | ReasoningWirePolicy::ReasoningObject => {}
            _ => {
                body.insert("max_tokens".to_owned(), total.into());
            }
        }
        if policy == ReasoningWirePolicy::Zai {
            body.insert(
                "thinking".to_owned(),
                serde_json::json!({ "type": "disabled" }),
            );
        }
        return Ok(());
    }

    let effort = parameters.reasoning_effort.map(reasoning_effort);
    let reasoning_object = || {
        let mut reasoning = serde_json::Map::new();
        if let Some(effort) = effort {
            reasoning.insert("effort".to_owned(), effort.into());
        }
        if let Some(budget) = parameters.reasoning_budget_tokens {
            reasoning.insert("max_tokens".to_owned(), budget.into());
        }
        serde_json::Value::Object(reasoning)
    };
    match policy {
        ReasoningWirePolicy::Ignored => {}
        ReasoningWirePolicy::ReasoningObject => {
            body.insert("reasoning".to_owned(), reasoning_object());
        }
        ReasoningWirePolicy::MaxCompletionTokensAndReasoningObject => {
            body.remove("max_tokens");
            body.insert("max_completion_tokens".to_owned(), total.into());
            if let Some(effort) = effort {
                body.insert("reasoning_effort".to_owned(), effort.into());
            }
            body.insert("reasoning".to_owned(), reasoning_object());
        }
        ReasoningWirePolicy::MaxCompletionTokens => {
            body.remove("max_tokens");
            body.insert("max_completion_tokens".to_owned(), total.into());
            if let Some(effort) = effort {
                body.insert("reasoning_effort".to_owned(), effort.into());
            }
        }
        ReasoningWirePolicy::MaxTokens => {
            body.insert("max_tokens".to_owned(), total.into());
            if let Some(effort) = effort {
                body.insert("reasoning_effort".to_owned(), effort.into());
            }
        }
        ReasoningWirePolicy::OpenRouter => {
            body.remove("max_tokens");
            body.insert("max_completion_tokens".to_owned(), total.into());
            let reasoning = if let Some(effort) = effort {
                serde_json::json!({ "effort": effort })
            } else if let Some(budget) = parameters.reasoning_budget_tokens {
                serde_json::json!({ "max_tokens": budget })
            } else {
                serde_json::json!({})
            };
            body.insert("reasoning".to_owned(), reasoning);
        }
        ReasoningWirePolicy::EnableThinking => {
            body.insert("max_tokens".to_owned(), total.into());
            if let Some(effort) = effort {
                body.insert("reasoning_effort".to_owned(), effort.into());
            }
            body.insert("enable_thinking".to_owned(), true.into());
            if let Some(budget) = parameters.reasoning_budget_tokens {
                body.insert("thinking_budget".to_owned(), budget.into());
            }
        }
        ReasoningWirePolicy::Zai => {
            body.insert("max_tokens".to_owned(), total.into());
            body.insert(
                "thinking".to_owned(),
                serde_json::json!({ "type": "enabled" }),
            );
            if let Some(effort) = effort {
                body.insert("reasoning_effort".to_owned(), effort.into());
            }
        }
    }
    Ok(())
}

const fn reasoning_effort(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        // The OpenAI reasoning_effort field accepts low/medium/high; XHigh and Max
        // clamp to "high" and take their extra budget from the resolved budget.
        ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => "high",
    }
}

fn apply_cache_control(parameters: &ResolvedChatParameters, messages: &mut [WireMessage]) {
    let Some(PromptCaching::Enabled { retention }) = parameters.prompt_caching else {
        return;
    };
    let control = WireCacheControl {
        kind: "ephemeral",
        ttl: (retention == PromptCacheRetention::OneHour).then_some("1h"),
    };
    if let Some(system) = messages
        .iter_mut()
        .find(|message| matches!(message.role.as_ref(), "system" | "developer"))
    {
        system.cache_control = Some(control);
    }
    if let Some(user) = messages
        .iter_mut()
        .rev()
        .find(|message| message.role == "user" && message.tool_call_id.is_none())
    {
        user.cache_control = Some(control);
    }
}

fn parse_response(response: JsonResponse) -> Result<InferenceOutcome, AdapterError> {
    if let Some(error) = AdapterError::from_response(&response) {
        return Err(error);
    }
    let header_request_id = response.request_id.clone();
    let parsed: OpenAiResponse =
        serde_json::from_slice(&response.body).map_err(|_| AdapterError::MalformedResponse)?;
    if parsed.choices.is_empty() {
        return Err(AdapterError::EmptyResponse);
    }

    let mut candidates = Vec::with_capacity(parsed.choices.len());
    let mut warnings = Vec::new();
    let mut finish_reason = FinishReason::Stop;
    let mut provider_finish_reason = None;
    let mut has_content = false;
    let mut ordinals = HashSet::with_capacity(parsed.choices.len());
    for (position, choice) in parsed.choices.into_iter().enumerate() {
        if position == 0 {
            provider_finish_reason.clone_from(&choice.finish_reason);
        }
        let index = choice.index.unwrap_or(position as u64);
        let ordinal = u16::try_from(index).map_err(|_| AdapterError::MalformedResponse)?;
        if !ordinals.insert(ordinal) {
            return Err(AdapterError::MalformedResponse);
        }
        let message = choice.message.ok_or(AdapterError::MalformedResponse)?;
        let tool_calls = message
            .tool_calls
            .into_iter()
            .filter_map(|call| {
                let function = call.function?;
                Some((call.id, function.name?, function.arguments))
            })
            .enumerate()
            .map(|(position, (id, name, arguments))| parse_tool_call(position, id, name, arguments))
            .collect::<Result<Vec<_>, _>>()?;
        let raw_text = message
            .content
            .map(MessageContent::into_text)
            .unwrap_or_default();
        let (text, tagged_reasoning) =
            crate::streaming::stream_normalize::split_complete_thinking(&raw_text);
        let explicit_reasoning = [message.reasoning, message.reasoning_content]
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        let reasoning = crate::streaming::stream_normalize::merge_complete_reasoning(
            tagged_reasoning,
            explicit_reasoning.iter().map(String::as_str),
        );
        let media = crate::media::openai_generated_images(&message.images);
        has_content |= !text.trim().is_empty()
            || !reasoning.trim().is_empty()
            || !tool_calls.is_empty()
            || !media.is_empty();
        let mut parts = Vec::new();
        if !reasoning.is_empty() {
            parts.push(MessagePart::ReasoningSummary { text: reasoning });
        }
        if !text.is_empty() {
            parts.push(MessagePart::Text { text });
        }
        if position == 0 && choice.finish_reason.as_deref() == Some("length") {
            finish_reason = FinishReason::Length;
        }
        match choice.finish_reason.as_deref() {
            Some("length") => {
                push_warning(&mut warnings, InferenceWarningCode::Truncated);
            }
            Some("content_filter") => {
                push_warning(&mut warnings, InferenceWarningCode::SafetyTransformed);
            }
            Some("tool_calls" | "function_call" | "stop") => {}
            _ => push_warning(&mut warnings, InferenceWarningCode::ProviderDegraded),
        }
        candidates.push(InferenceCandidate {
            ordinal,
            parts,
            tool_calls,
            provider_replay: None,
            media,
        });
    }
    if !has_content
        && !warnings.contains(&InferenceWarningCode::SafetyTransformed)
        && !warnings.contains(&InferenceWarningCode::ProviderDegraded)
    {
        return Err(AdapterError::EmptyResponse);
    }
    let outcome = InferenceOutcome {
        provider_response_id: parsed.id,
        candidates,
        usage: parsed.usage.and_then(|usage| {
            let (cached_input_tokens, reasoning_tokens) =
                crate::common::openai_usage_details(&usage.details);
            let (cache_write_tokens, web_search_requests) =
                crate::common::openai_usage_extras(&usage.details);
            let (image_tokens, audio_tokens, total_tokens) =
                crate::common::usage_modalities(&usage.details);
            Some(InferenceUsage {
                provider_reported_cost: crate::common::openai_reported_cost(&usage.details),
                cache_write_tokens,
                web_search_requests,
                cached_input_tokens,
                reasoning_tokens,
                image_tokens,
                audio_tokens,
                total_tokens,
                input_tokens: usage.input()?,
                output_tokens: usage.output()?,
            })
        }),
        finish_reason,
        provider_finish_reason,
        provider_request_id: header_request_id,
        warning_codes: warnings,
    };
    outcome
        .validate()
        .map_err(|_| AdapterError::MalformedResponse)?;
    Ok(outcome)
}

/// A buffered tool call: calls without a function name are skipped, a
/// missing id is synthesized and complete legacy argument forms are accepted.
fn parse_tool_call(
    position: usize,
    id: Option<String>,
    name: String,
    arguments: Option<serde_json::Value>,
) -> Result<ProposedToolCall, AdapterError> {
    let (arguments, raw_arguments) = crate::common::checked_tool_argument_value(arguments)
        .inspect_err(|_| {
            tracing::warn!(
                reason = "invalid_tool_arguments",
                "provider tool arguments are incomplete or not an object"
            );
        })?;
    let call = ProposedToolCall {
        provider_call_id: Some(
            id.filter(|id| !id.is_empty())
                .unwrap_or_else(|| crate::common::synthesized_call_id(position)),
        ),
        name,
        arguments,
        raw_arguments,
        provider_replay: None,
    };
    call.validate()
        .map_err(|_| AdapterError::MalformedResponse)?;
    Ok(call)
}

fn push_warning(warnings: &mut Vec<InferenceWarningCode>, warning: InferenceWarningCode) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

pub(crate) struct WireMessage {
    role: Cow<'static, str>,
    content: Option<String>,
    tool_calls: Vec<WireToolCall>,
    tool_call_id: Option<String>,
    cache_control: Option<WireCacheControl>,
    /// Multimodal content parts, sent instead of `content` when present.
    parts: Option<serde_json::Value>,
}

impl WireMessage {
    #[cfg(test)]
    fn text(role: &'static str, content: impl Into<String>) -> Self {
        Self {
            role: Cow::Borrowed(role),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
            cache_control: None,
            parts: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct WireToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireFunctionCall,
}

#[derive(Debug, Clone, Serialize)]
struct WireFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Serialize)]
struct WireToolDefinition {
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireFunctionDefinition,
}

#[derive(Serialize)]
struct WireFunctionDefinition {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    parameters: serde_json::Value,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct WireCacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'static str>,
}

#[derive(Serialize)]
struct CachedTextContent<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    cache_control: WireCacheControl,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WireParameters {
    pub(crate) temperature: Option<f64>,
    pub(crate) top_p: Option<f64>,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) context_length: Option<u32>,
    pub(crate) frequency_penalty: Option<f64>,
    pub(crate) presence_penalty: Option<f64>,
}

#[derive(Serialize)]
struct OpenAiRequest {
    model: String,
    messages: Vec<WireMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_length: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<WireToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

impl Serialize for WireMessage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("OpenAiMessage", 4)?;
        state.serialize_field("role", self.role.as_ref())?;
        if let Some(parts) = &self.parts {
            let mut parts = parts.clone();
            if let Some(cache_control) = self.cache_control
                && let Some(last) = parts
                    .as_array_mut()
                    .and_then(|parts| parts.last_mut())
                    .and_then(serde_json::Value::as_object_mut)
                && last.get("type").and_then(serde_json::Value::as_str) == Some("text")
            {
                last.insert(
                    "cache_control".to_owned(),
                    serde_json::to_value(cache_control).map_err(serde::ser::Error::custom)?,
                );
            }
            state.serialize_field("content", &parts)?;
        } else if let Some(cache_control) = self.cache_control {
            let content = self.content.as_deref().unwrap_or_default();
            state.serialize_field(
                "content",
                &[CachedTextContent {
                    kind: "text",
                    text: content,
                    cache_control,
                }],
            )?;
        } else {
            state.serialize_field("content", &self.content)?;
        }
        if !self.tool_calls.is_empty() {
            state.serialize_field("tool_calls", &self.tool_calls)?;
        }
        if let Some(tool_call_id) = &self.tool_call_id {
            state.serialize_field("tool_call_id", tool_call_id)?;
        }
        state.end()
    }
}

#[derive(Deserialize)]
struct OpenAiResponse {
    id: Option<String>,
    choices: Vec<OpenAiChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    index: Option<u64>,
    message: Option<OpenAiResponseMessage>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiResponseMessage {
    content: Option<MessageContent>,
    reasoning: Option<serde_json::Value>,
    reasoning_content: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "crate::common::null_as_default")]
    tool_calls: Vec<OpenAiResponseToolCall>,
    #[serde(default, deserialize_with = "crate::common::null_as_default")]
    images: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct OpenAiResponseToolCall {
    id: Option<String>,
    function: Option<OpenAiResponseFunctionCall>,
}

#[derive(Deserialize)]
struct OpenAiResponseFunctionCall {
    name: Option<String>,
    arguments: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Deserialize)]
struct ContentPart {
    text: Option<String>,
    content: Option<String>,
}

pub(crate) fn content_parts_text(parts: &serde_json::Value) -> String {
    MessageContent::deserialize(parts).map_or_else(|_| String::new(), MessageContent::into_text)
}

impl MessageContent {
    fn into_text(self) -> String {
        let fragments = match self {
            Self::Text(text) => vec![text],
            Self::Parts(parts) => parts
                .into_iter()
                .filter_map(|part| part.text.or(part.content))
                .collect(),
        };
        fragments
            .into_iter()
            .filter(|fragment| !skip_image_data(fragment))
            .collect()
    }
}

#[derive(Deserialize)]
struct OpenAiUsage {
    #[serde(flatten)]
    details: serde_json::Map<String, serde_json::Value>,
    #[serde(default, deserialize_with = "crate::common::lenient_u64")]
    prompt_tokens: Option<u64>,
    #[serde(default, deserialize_with = "crate::common::lenient_u64")]
    input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "crate::common::lenient_u64")]
    prompt_eval_count: Option<u64>,
    #[serde(default, deserialize_with = "crate::common::lenient_u64")]
    completion_tokens: Option<u64>,
    #[serde(default, deserialize_with = "crate::common::lenient_u64")]
    output_tokens: Option<u64>,
    #[serde(default, deserialize_with = "crate::common::lenient_u64")]
    eval_count: Option<u64>,
}

impl OpenAiUsage {
    fn input(&self) -> Option<u64> {
        self.prompt_eval_count
            .or(self.prompt_tokens)
            .or(self.input_tokens)
    }

    fn output(&self) -> Option<u64> {
        self.eval_count
            .or(self.completion_tokens)
            .or(self.output_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lettuce_conversations::{
        ContextAttributions, ContextBudgetReport, PortError, ProviderFailure, ProviderFailureKind,
        ProviderNeutralMessage, ToolDefinition, ToolOutput, TranscriptToolCall,
        TranscriptToolResult,
    };
    use lettuce_models::{
        ChatProfileWarning, ModelCapabilities, ProviderProtocol, ReasoningEffort, ReasoningMode,
    };

    fn reasoning_parameters() -> ResolvedChatParameters {
        ResolvedChatParameters {
            visible_max_output_tokens: Some(100),
            reasoning_mode: Some(ReasoningMode::Enabled),
            reasoning_effort: Some(ReasoningEffort::Medium),
            reasoning_budget_tokens: Some(20),
            total_completion_allowance: Some(120),
            ..crate::integration_tests::parameters()
        }
    }

    fn base_body() -> serde_json::Map<String, serde_json::Value> {
        serde_json::json!({ "max_tokens": 100 })
            .as_object()
            .expect("object")
            .clone()
    }

    fn test_profile() -> ResolvedChatProfile {
        ResolvedChatProfile {
            model_profile_id: lettuce_types::ModelProfileId::new(),
            model_revision: lettuce_types::Revision::INITIAL,
            provider_account_id: lettuce_types::ProviderAccountId::new(),
            provider_account_revision: lettuce_types::Revision::INITIAL,
            secret_owner_id: lettuce_settings::SecretOwnerId::new(),
            external_model_id: "test-model".to_owned(),
            model_display_name: "Test model".into(),
            provider_label: Some("Test account".into()),
            provider_kind: "openai".to_owned(),
            provider_protocol: ProviderProtocol::OpenAiCompatible,
            endpoint: Some("https://api.openai.com".to_owned()),
            provider_config: ProviderConfig::Standard,
            streaming_enabled: true,
            allow_invalid_tls: false,
            capabilities: ModelCapabilities::default(),
            parameters: crate::integration_tests::parameters(),
            api_key_ref: None,
            secret_headers: Vec::new(),
            warnings: Vec::<ChatProfileWarning>::new(),
            llama_cpp: None,
        }
    }

    #[test]
    fn encodes_tool_definitions_choice_and_replay_messages_exactly() {
        let execution_id = lettuce_types::ToolExecutionId::new();
        let context = ProviderNeutralContext {
            messages: vec![
                ProviderNeutralMessage {
                    role: MessageRole::Assistant,
                    parts: vec![ProviderContextPart::ToolCall(TranscriptToolCall {
                        execution_id,
                        provider_call_id: Some("call-1".to_owned()),
                        name: "create_memory".to_owned(),
                        arguments: serde_json::json!({"content": "one"}),
                        raw_arguments: Some(r#"{"content":"one"}"#.to_owned()),
                        provider_replay: None,
                    })],
                },
                ProviderNeutralMessage {
                    role: MessageRole::User,
                    parts: vec![ProviderContextPart::ToolResult(TranscriptToolResult {
                        execution_id,
                        provider_call_id: Some("call-1".to_owned()),
                        name: "create_memory".to_owned(),
                        output: ToolOutput {
                            value: serde_json::json!({"ok": true}),
                            is_error: false,
                        },
                    })],
                },
            ],
            attributions: ContextAttributions::default(),
            budget: ContextBudgetReport::default(),
        };
        context.validate().expect("tool transcript");
        let tools = ToolRequest {
            definitions: vec![ToolDefinition {
                name: "create_memory".to_owned(),
                description: Some("Create one memory".to_owned()),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"content": {"type": "string"}},
                    "required": ["content"]
                }),
                version: 1,
            }],
            choice: ToolChoice::Named {
                name: "create_memory".to_owned(),
            },
        };
        let profile = test_profile();
        let messages = wire_messages(
            &context,
            &crate::providers::openai::OpenAi,
            &ProviderConfig::Standard,
            &crate::media::Attachments::new(),
            (false, false),
        )
        .expect("messages");
        let body = encode_request(
            &crate::providers::openai::OpenAi,
            &profile,
            &ProviderConfig::Standard,
            messages,
            Some(&tools),
            false,
        )
        .expect("request");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            body["messages"],
            serde_json::json!([
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "create_memory",
                            "arguments": "{\"content\":\"one\"}"
                        }
                    }]
                },
                {"role": "tool", "content": "{\"ok\":true}", "tool_call_id": "call-1"}
            ])
        );
        assert_eq!(
            body["tool_choice"],
            serde_json::json!({
                "type": "function",
                "function": {"name": "create_memory"}
            })
        );
        assert_eq!(body["tools"][0]["function"]["name"], "create_memory");
        assert!(body["tools"][0]["function"].get("version").is_none());
    }

    #[test]
    fn provider_tool_choice_policies_keep_their_legacy_wire_differences() {
        assert_eq!(
            crate::providers::mistral::Mistral
                .tool_choice(&ToolChoice::Required, &ProviderConfig::Standard)
                .expect("mistral choice"),
            Some("any".into())
        );

        let cases = [
            (
                lettuce_models::CustomToolChoiceMode::Auto,
                Some("auto".into()),
            ),
            (
                lettuce_models::CustomToolChoiceMode::Required,
                Some("required".into()),
            ),
            (
                lettuce_models::CustomToolChoiceMode::None,
                Some("none".into()),
            ),
            (lettuce_models::CustomToolChoiceMode::Omit, None),
        ];
        for (mode, expected) in cases {
            let config = ProviderConfig::Custom(lettuce_models::CustomProviderConfig {
                tool_choice_mode: mode,
                ..Default::default()
            });
            assert_eq!(
                crate::providers::custom::Custom
                    .tool_choice(&ToolChoice::Required, &config)
                    .expect("custom choice"),
                expected
            );
        }
        let passthrough = ProviderConfig::Custom(lettuce_models::CustomProviderConfig {
            tool_choice_mode: lettuce_models::CustomToolChoiceMode::Passthrough,
            ..Default::default()
        });
        assert_eq!(
            crate::providers::custom::Custom
                .tool_choice(
                    &ToolChoice::Named {
                        name: "create_memory".to_owned(),
                    },
                    &passthrough,
                )
                .expect("passthrough"),
            Some(serde_json::json!({
                "type": "function",
                "function": {"name": "create_memory"}
            }))
        );
    }

    #[test]
    fn custom_provider_restores_opt_in_chat_template_kwargs() {
        let config = ProviderConfig::Custom(lettuce_models::CustomProviderConfig {
            send_chat_template_kwargs: true,
            ..Default::default()
        });
        let mut profile = test_profile();
        profile.provider_kind = "custom".to_owned();
        profile.provider_config = config.clone();
        let body = encode_request(
            &crate::providers::custom::Custom,
            &profile,
            &config,
            vec![WireMessage::text("user", "hello")],
            None,
            false,
        )
        .expect("custom request");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            body["chat_template_kwargs"],
            serde_json::json!({"enable_thinking": false})
        );
    }

    #[test]
    fn cache_control_marks_only_the_final_tool_definition() {
        let mut parameters = crate::integration_tests::parameters();
        parameters.prompt_caching = Some(PromptCaching::Enabled {
            retention: PromptCacheRetention::OneHour,
        });
        let mut body = serde_json::json!({
            "tools": [
                {"type": "function", "function": {"name": "first"}},
                {"type": "function", "function": {"name": "last"}}
            ]
        })
        .as_object()
        .expect("object")
        .clone();

        apply_tool_cache_control(&parameters, &mut body);

        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body["tools"][1]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn openai_reasoning_switches_to_total_completion_allowance() {
        let mut body = base_body();
        apply_reasoning(
            ReasoningWirePolicy::MaxCompletionTokens,
            &reasoning_parameters(),
            &mut body,
        )
        .expect("reasoning wire");
        assert_eq!(
            serde_json::Value::Object(body),
            serde_json::json!({
                "max_completion_tokens": 120,
                "reasoning_effort": "medium",
            })
        );
    }

    #[test]
    fn openrouter_uses_one_nested_reasoning_control() {
        let mut body = base_body();
        apply_reasoning(
            ReasoningWirePolicy::OpenRouter,
            &reasoning_parameters(),
            &mut body,
        )
        .expect("reasoning wire");
        assert_eq!(
            serde_json::Value::Object(body),
            serde_json::json!({
                "max_completion_tokens": 120,
                "reasoning": { "effort": "medium" },
            })
        );

        let mut parameters = reasoning_parameters();
        parameters.reasoning_effort = None;
        let mut body = base_body();
        apply_reasoning(ReasoningWirePolicy::OpenRouter, &parameters, &mut body)
            .expect("reasoning wire");
        assert_eq!(body["reasoning"], serde_json::json!({ "max_tokens": 20 }));
    }

    #[test]
    fn qwen_and_moonshot_emit_explicit_thinking_fields() {
        let mut body = base_body();
        apply_reasoning(
            ReasoningWirePolicy::EnableThinking,
            &reasoning_parameters(),
            &mut body,
        )
        .expect("reasoning wire");
        assert_eq!(body["max_tokens"], 120);
        assert_eq!(body["enable_thinking"], true);
        assert_eq!(body["thinking_budget"], 20);
        assert_eq!(body["reasoning_effort"], "medium");
    }

    #[test]
    fn zai_always_emits_an_explicit_thinking_state() {
        let mut enabled = base_body();
        apply_reasoning(
            ReasoningWirePolicy::Zai,
            &reasoning_parameters(),
            &mut enabled,
        )
        .expect("reasoning wire");
        assert_eq!(
            enabled["thinking"],
            serde_json::json!({ "type": "enabled" })
        );
        assert_eq!(enabled["max_tokens"], 120);

        let mut disabled_parameters = reasoning_parameters();
        disabled_parameters.reasoning_mode = Some(ReasoningMode::Disabled);
        disabled_parameters.reasoning_effort = None;
        disabled_parameters.reasoning_budget_tokens = None;
        disabled_parameters.total_completion_allowance = Some(100);
        let mut disabled = base_body();
        apply_reasoning(
            ReasoningWirePolicy::Zai,
            &disabled_parameters,
            &mut disabled,
        )
        .expect("reasoning wire");
        assert_eq!(
            disabled["thinking"],
            serde_json::json!({ "type": "disabled" })
        );
        assert!(disabled.get("reasoning_effort").is_none());
    }

    #[test]
    fn reasoning_off_still_adds_the_budget_to_the_output_cap_like_legacy() {
        let mut parameters = reasoning_parameters();
        parameters.reasoning_mode = None;
        for policy in [
            ReasoningWirePolicy::MaxCompletionTokens,
            ReasoningWirePolicy::MaxTokens,
            ReasoningWirePolicy::OpenRouter,
            ReasoningWirePolicy::EnableThinking,
            ReasoningWirePolicy::MaxCompletionTokensAndReasoningObject,
        ] {
            let mut body = base_body();
            apply_reasoning(policy, &parameters, &mut body).expect("reasoning wire");
            assert_eq!(
                serde_json::Value::Object(body),
                serde_json::json!({ "max_tokens": 120 }),
                "{policy:?}"
            );
        }
        for policy in [
            ReasoningWirePolicy::Ignored,
            ReasoningWirePolicy::ReasoningObject,
        ] {
            let mut body = base_body();
            apply_reasoning(policy, &parameters, &mut body).expect("reasoning wire");
            assert_eq!(body["max_tokens"], 100, "{policy:?}");
        }
    }

    #[test]
    fn legacy_reasoning_objects_for_custom_lm_studio_and_mistral() {
        let parameters = reasoning_parameters();
        let mut custom = base_body();
        apply_reasoning(
            ReasoningWirePolicy::ReasoningObject,
            &parameters,
            &mut custom,
        )
        .expect("reasoning wire");
        assert_eq!(
            serde_json::Value::Object(custom),
            serde_json::json!({
                "max_tokens": 100,
                "reasoning": { "effort": "medium", "max_tokens": 20 },
            })
        );
        let mut lm_studio = base_body();
        apply_reasoning(
            ReasoningWirePolicy::MaxCompletionTokensAndReasoningObject,
            &parameters,
            &mut lm_studio,
        )
        .expect("reasoning wire");
        assert_eq!(
            serde_json::Value::Object(lm_studio),
            serde_json::json!({
                "max_completion_tokens": 120,
                "reasoning_effort": "medium",
                "reasoning": { "effort": "medium", "max_tokens": 20 },
            })
        );
        let mut mistral = base_body();
        apply_reasoning(ReasoningWirePolicy::Ignored, &parameters, &mut mistral)
            .expect("reasoning wire");
        assert_eq!(
            serde_json::Value::Object(mistral),
            serde_json::json!({ "max_tokens": 100 })
        );
        let mut bare = reasoning_parameters();
        bare.reasoning_effort = None;
        bare.reasoning_budget_tokens = None;
        bare.total_completion_allowance = Some(100);
        let mut openrouter = base_body();
        apply_reasoning(ReasoningWirePolicy::OpenRouter, &bare, &mut openrouter)
            .expect("reasoning wire");
        assert_eq!(openrouter["reasoning"], serde_json::json!({}));
    }

    fn response(body: &str) -> JsonResponse {
        JsonResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            request_id: None,
            retry_after: None,
            content_type: None,
        }
    }

    #[test]
    fn legacy_usage_details_match_buffered_and_streamed_responses() {
        use crate::streaming::stream_framing::StreamRecord;
        use crate::streaming::stream_normalize::{StreamNormalizer, StreamProtocol};
        let cases = [
            (
                serde_json::json!({"cacheRead":0,"thinkingTokens":4,"prompt_tokens_details":{"cached_tokens":9},"completion_tokens_details":{"reasoning_tokens":8}}),
                Some(0),
                Some(4),
            ),
            (
                serde_json::json!({"prompt_tokens_details":{"cachedTokens":2},"completion_tokens_details":{"reasoningTokens":0}}),
                Some(2),
                Some(0),
            ),
            (
                serde_json::json!({"cache_read":-1,"reasoning_tokens":"invalid","prompt_tokens_details":{"cached_tokens":3},"completion_tokens_details":{"reasoning_tokens":1}}),
                Some(3),
                Some(1),
            ),
            (
                serde_json::json!({"cacheRead":-1,"thinkingTokens":1.5}),
                None,
                None,
            ),
        ];
        for (mut usage, cached, reasoning) in cases {
            usage["cost"] = (-1).into();
            usage["total_cost"] = "0.0125".into();
            usage["server_tool_use"] =
                serde_json::json!({"web_search_requests": -1, "webSearchRequests": 0});
            if usage.get("prompt_tokens_details").is_none() {
                usage["prompt_tokens_details"] = serde_json::json!({});
            }
            usage["prompt_tokens_details"]["cacheWriteTokens"] = 3.into();
            usage["prompt_tokens"] = 10.into();
            usage["completion_tokens"] = 5.into();
            let buffered = serde_json::json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":usage});
            let buffered = parse_response(response(&buffered.to_string()))
                .expect("buffered response")
                .usage
                .expect("usage");
            let mut stream = StreamNormalizer::new(StreamProtocol::OpenAi, None);
            let payload = serde_json::json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":usage});
            stream
                .consume(&StreamRecord {
                    event: None,
                    data: payload.to_string(),
                })
                .expect("stream response");
            stream
                .consume(&StreamRecord {
                    event: None,
                    data: "[DONE]".into(),
                })
                .expect("terminal");
            let (_, streamed) = stream.finish().expect("finished stream");
            assert_eq!(streamed.usage, Some(buffered.clone()));
            assert_eq!(buffered.cached_input_tokens, cached);
            assert_eq!(buffered.reasoning_tokens, reasoning);
            assert_eq!(buffered.cache_write_tokens, Some(3));
            assert_eq!(buffered.web_search_requests, Some(0));
            assert_eq!(
                buffered.provider_reported_cost.map(|value| value.get()),
                Some(0.0125)
            );
        }
    }

    #[test]
    fn image_audio_and_total_tokens_follow_legacy_usage_lookup() {
        use crate::streaming::stream_framing::StreamRecord;
        use crate::streaming::stream_normalize::{StreamNormalizer, StreamProtocol};
        let cases = [
            (
                serde_json::json!({"imageTokens":7,"audio_tokens":2,"totalTokens":40,"prompt_tokens_details":{"image_tokens":1,"audio_tokens":9}}),
                Some(7),
                Some(2),
                Some(40),
            ),
            (
                serde_json::json!({"prompt_tokens_details":{"imageTokens":5,"cached_tokens":8},"completion_tokens_details":{"audioTokens":3},"total_tokens":16}),
                Some(5),
                Some(3),
                Some(16),
            ),
            (
                serde_json::json!({"completion_tokens_details":{"image_tokens":1290}}),
                Some(1290),
                None,
                None,
            ),
            (
                serde_json::json!({"prompt_tokens_details":{"cached_tokens":8}}),
                None,
                None,
                None,
            ),
        ];
        for (mut usage, image, audio, total) in cases {
            usage["prompt_tokens"] = 10.into();
            usage["completion_tokens"] = 5.into();
            let buffered = serde_json::json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":usage});
            let buffered = parse_response(response(&buffered.to_string()))
                .expect("buffered response")
                .usage
                .expect("usage");
            let mut stream = StreamNormalizer::new(StreamProtocol::OpenAi, None);
            for data in [
                serde_json::json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":usage}).to_string(),
                serde_json::json!({"choices":[],"usage":{"completion_tokens":5}}).to_string(),
                "[DONE]".to_owned(),
            ] {
                stream
                    .consume(&StreamRecord { event: None, data })
                    .expect("stream record");
            }
            let (_, streamed) = stream.finish().expect("finished stream");
            assert_eq!(streamed.usage, Some(buffered.clone()));
            assert_eq!(buffered.image_tokens, image);
            assert_eq!(buffered.audio_tokens, audio);
            assert_eq!(buffered.total_tokens, total);
        }
    }

    #[test]
    fn message_images_become_candidate_media_and_an_image_only_reply_is_not_empty() {
        let outcome = parse_response(response(
            r#"{"choices":[{"message":{"role":"assistant","content":null,"images":[{"type":"image_url","image_url":{"url":"data:image/webp;base64,UklGRg=="}}]},"finish_reason":"stop"}]}"#,
        ))
        .expect("image-only reply");
        assert!(outcome.candidates[0].parts.is_empty());
        assert_eq!(
            outcome.candidates[0].media,
            vec![lettuce_conversations::GeneratedMedia {
                mime_type: "image/webp".into(),
                base64_data: "UklGRg==".into(),
            }]
        );
        assert!(matches!(
            parse_response(response(
                r#"{"choices":[{"message":{"content":"","images":[{"image_url":{"url":"https://cdn.example/a.png"}}]},"finish_reason":"stop"}]}"#,
            )),
            Err(AdapterError::EmptyResponse)
        ));
    }

    #[test]
    fn maps_ordered_text_choices_and_optional_usage_without_response_id_coupling() {
        let outcome = parse_response(response(
            r#"{
                "id":"response-canary",
                "choices":[
                    {"index":7,"message":{"role":"assistant","content":"first"},"finish_reason":"stop"},
                    {"index":2,"message":{"role":"assistant","content":"second"},"finish_reason":"length"}
                ],
                "usage":{"prompt_tokens":7,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":2},"completion_tokens_details":{"reasoning_tokens":1}}
            }"#,
        ))
        .expect("valid response");
        assert_eq!(outcome.finish_reason, FinishReason::Stop);
        assert_eq!(outcome.candidates.len(), 2);
        assert_eq!(outcome.candidates[0].ordinal, 7);
        assert_eq!(outcome.candidates[1].ordinal, 2);
        assert_eq!(
            outcome.candidates[0].parts,
            vec![MessagePart::Text {
                text: "first".to_owned()
            }]
        );
        assert_eq!(
            outcome.usage,
            Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: Some(2),
                reasoning_tokens: Some(1),
                input_tokens: 7,
                output_tokens: 3
            })
        );
        assert_eq!(outcome.warning_codes, vec![InferenceWarningCode::Truncated]);
        assert_eq!(outcome.provider_finish_reason.as_deref(), Some("stop"));
        assert!(outcome.provider_request_id.is_none());
    }

    #[test]
    fn preserves_header_request_id_separately_from_response_body_id() {
        let outcome = parse_response(JsonResponse {
            status: 200,
            body: br#"{"id":"response-id","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#.to_vec(),
            request_id: Some("request-id".to_owned()),
            retry_after: None,
            content_type: None,
        })
        .expect("valid response");
        assert_eq!(outcome.provider_request_id.as_deref(), Some("request-id"));
        assert_eq!(outcome.provider_response_id.as_deref(), Some("response-id"));
        assert_eq!(outcome.provider_finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn tolerates_missing_choice_index_partial_usage_and_blank_content() {
        let outcome = parse_response(response(
            r#"{"choices":[{"message":{"content":"a"},"finish_reason":"stop"},{"message":{"content":"b"}}],"usage":{"total_tokens":5}}"#,
        ))
        .expect("index-less choices");
        assert_eq!(outcome.candidates[0].ordinal, 0);
        assert_eq!(outcome.candidates[1].ordinal, 1);
        assert!(outcome.usage.is_none());
        let outcome = parse_response(response(
            r#"{"choices":[{"index":0,"message":{"content":"a"}}],"usage":{"input_tokens":2,"output_tokens":3}}"#,
        ))
        .expect("aliased usage");
        assert_eq!(
            outcome.usage,
            Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 2,
                output_tokens: 3
            })
        );
        assert_eq!(
            parse_response(response(
                r#"{"choices":[{"index":0,"message":{"content":"   "},"finish_reason":"stop"}]}"#,
            )),
            Err(AdapterError::EmptyResponse)
        );
    }

    #[test]
    fn openai_compatible_buffered_chat_and_model_lists_surface_errors_inside_successful_responses()
    {
        let mut reply = response(r#"{"error":{"code":"429","message":"Quota exhausted"}}"#);
        reply.request_id = Some("upstream".into());
        for error in [
            crate::common::decode_json(&reply).expect_err("model list error"),
            parse_response(reply).expect_err("chat error"),
        ] {
            let AdapterError::Provider(failure) = error else {
                panic!("missing provider error");
            };
            assert_eq!(failure.status, 429);
            assert_eq!(failure.message.as_deref(), Some("Quota exhausted"));
            assert_eq!(failure.request_id.as_deref(), Some("upstream"));
        }
        let ok = response(r#"{"error":null,"choices":[{"message":{"content":"ok"}}]}"#);
        assert!(parse_response(ok).is_ok());
    }

    #[test]
    fn joins_text_parts_when_content_is_an_array() {
        let outcome = parse_response(response(
            r#"{"choices":[{"index":0,"message":{"content":[{"type":"text","text":"first "},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}},{"type":"text","text":"data:image/png;base64,BBBB"},{"type":"text","text":"second"}]},"finish_reason":"stop"}]}"#,
        ))
        .expect("array content");
        assert_eq!(
            outcome.candidates[0].parts,
            vec![MessagePart::Text {
                text: "first second".to_owned()
            }]
        );
    }

    #[test]
    fn merges_consecutive_same_role_messages_with_blank_lines() {
        let merged = merge_same_role(vec![
            WireMessage::text("system", "a"),
            WireMessage::text("system", ""),
            WireMessage::text("system", "b"),
            WireMessage::text("user", "c"),
            WireMessage::text("assistant", ""),
            WireMessage::text("assistant", "d"),
        ]);
        let rendered: Vec<(&str, &str)> = merged
            .iter()
            .map(|message| {
                (
                    message.role.as_ref(),
                    message.content.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            rendered,
            vec![("system", "a\n\n\n\nb"), ("user", "c"), ("assistant", "d")]
        );
    }

    #[test]
    fn buffered_tool_response_preserves_mixed_content_and_rejects_truncated_arguments() {
        let outcome = parse_response(response(
            r#"{"choices":[{"message":{"content":"Saving this.","reasoning":"Check lasting facts.","tool_calls":[{"id":"a","function":{"name":"done","arguments":{"summary":"Complete"}}}]},"finish_reason":"tool_calls"}]}"#,
        )).expect("mixed tool response");
        assert_eq!(outcome.candidates[0].parts.len(), 2);
        assert_eq!(
            outcome.candidates[0].tool_calls[0].arguments,
            serde_json::json!({"summary":"Complete"})
        );
        assert!(outcome.candidates[0].provider_replay.is_none());
        assert_eq!(parse_response(response(
            r#"{"choices":[{"message":{"tool_calls":[{"function":{"name":"done","arguments":"{\"summary\":"}}]},"finish_reason":"tool_calls"}]}"#,
        )).expect_err("tool arguments contain incomplete JSON"), AdapterError::MalformedResponse);
    }

    #[test]
    fn buffered_tool_only_response_is_a_typed_outcome() {
        let outcome = parse_response(response(
            r#"{"choices":[{"index":0,"message":{"content":null,"tool_calls":[{"id":"call-1","type":"function","function":{"name":"create_memory","arguments":"{\"content\":\"remember\"}"}}]},"finish_reason":"tool_calls"}],"id":"id"}"#,
        ))
        .expect("tool-call outcome");
        assert_eq!(outcome.finish_reason, FinishReason::Stop);
        assert!(outcome.candidates[0].parts.is_empty());
        assert_eq!(outcome.candidates[0].tool_calls.len(), 1);
        assert_eq!(outcome.candidates[0].tool_calls[0].name, "create_memory");
        assert!(outcome.warning_codes.is_empty());
        assert!(outcome.usage.is_none());
    }

    #[test]
    fn buffered_openai_preserves_native_and_tagged_reasoning() {
        let outcome = parse_response(response(
            r#"{"choices":[{"index":0,"message":{"content":"<think>tagged</think>visible","reasoning_content":"native"},"finish_reason":"stop"}]}"#,
        ))
        .expect("reasoning response");
        assert_eq!(
            outcome.candidates[0].parts,
            vec![
                MessagePart::ReasoningSummary {
                    text: "tagged\n\nnative".to_owned()
                },
                MessagePart::Text {
                    text: "visible".to_owned()
                }
            ]
        );
    }

    #[test]
    fn rejects_malformed_success_and_maps_http_categories_without_exposing_body() {
        assert_eq!(
            parse_response(response("not-json")),
            Err(AdapterError::MalformedResponse)
        );
        let error = parse_response(JsonResponse {
            status: 401,
            body: b"secret-prompt-canary".to_vec(),
            request_id: None,
            retry_after: None,
            content_type: None,
        })
        .expect_err("provider rejection");
        assert!(matches!(
            error,
            AdapterError::Provider(ProviderFailure {
                kind: ProviderFailureKind::CredentialRejected,
                status: 401,
                ..
            })
        ));
        assert!(!format!("{error:?}").contains("secret-prompt-canary"));
        assert!(matches!(PortError::from(error), PortError::Provider(_)));

        let error = parse_response(JsonResponse {
            status: 429,
            body: br#"{"error":{"code":"rate_limit","message":"try later"}}"#.to_vec(),
            request_id: Some("request-id".to_owned()),
            retry_after: None,
            content_type: None,
        })
        .expect_err("provider rejection");
        let AdapterError::Provider(failure) = &error else {
            panic!("expected provider failure");
        };
        assert_eq!(failure.kind, ProviderFailureKind::Unavailable);
        assert_eq!(failure.status, 429);
        assert_eq!(failure.code.as_deref(), Some("rate_limit"));
        assert_eq!(failure.message.as_deref(), Some("try later"));
        assert_eq!(failure.request_id.as_deref(), Some("request-id"));
        assert!(!format!("{error:?}").contains("try later"));
    }

    #[test]
    fn validates_choice_indices_and_status_categories() {
        for body in [
            r#"{"choices":[{"index":1,"message":{"content":"a"}},{"index":1,"message":{"content":"b"}}]}"#,
            r#"{"choices":[{"index":65536,"message":{"content":"a"}}]}"#,
        ] {
            assert_eq!(
                parse_response(response(body)),
                Err(AdapterError::MalformedResponse)
            );
        }
        for (status, kind) in [
            (401, ProviderFailureKind::CredentialRejected),
            (403, ProviderFailureKind::CredentialRejected),
            (408, ProviderFailureKind::Unavailable),
            (429, ProviderFailureKind::Unavailable),
            (422, ProviderFailureKind::RequestRejected),
        ] {
            let actual = parse_response(JsonResponse {
                status,
                body: b"provider-error-canary".to_vec(),
                request_id: None,
                retry_after: None,
                content_type: None,
            })
            .expect_err("status must be classified");
            assert!(matches!(
                &actual,
                AdapterError::Provider(ProviderFailure {
                    kind: actual_kind,
                    status: actual_status,
                    ..
                }) if *actual_kind == kind && *actual_status == status
            ));
            assert!(matches!(PortError::from(actual), PortError::Provider(_)));
        }
    }

    #[test]
    fn nullable_tool_calls_and_non_integer_usage_are_tolerated_like_legacy() {
        let outcome = parse_response(response(
            r#"{"choices":[{"message":{"content":"  hi  ","tool_calls":null},"finish_reason":"stop"}],"usage":{"prompt_tokens":"12","completion_tokens":3,"input_tokens":1.5}}"#,
        ))
        .expect("legacy tooling.rs:660 ignored a null tool_calls");
        assert!(outcome.candidates[0].tool_calls.is_empty());
        let usage = outcome.usage.expect("usage");
        assert_eq!((usage.input_tokens, usage.output_tokens), (12, 3));
    }

    #[test]
    fn buffered_tool_calls_are_parsed_leniently_like_legacy_tooling() {
        let outcome = parse_response(response(
            r#"{"choices":[{"message":{"content":null,"tool_calls":[
                {"type":"function","function":{"name":"a","arguments":"<parameter=text>hi</parameter><parameter=n>2</parameter>"}},
                {"id":"b-id","function":{"name":"b","arguments":""}},
                {"id":"c-id","function":{"name":"c"}},
                {"id":"d-id","function":{"arguments":"{}"}}
            ]},"finish_reason":"tool_calls"}]}"#,
        ))
        .expect("lenient tool calls");
        let calls = &outcome.candidates[0].tool_calls;
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].provider_call_id.as_deref(), Some("tool_call_1"));
        assert_eq!(
            calls[0].arguments,
            serde_json::json!({"text": "hi", "n": 2})
        );
        assert_eq!(calls[1].arguments, serde_json::json!({}));
        assert_eq!(calls[2].provider_call_id.as_deref(), Some("c-id"));
    }

    #[test]
    fn tool_calls_finish_without_calls_keeps_the_text_reply() {
        let outcome = parse_response(response(
            r#"{"choices":[{"message":{"content":"plain"},"finish_reason":"tool_calls"}]}"#,
        ))
        .expect("text reply");
        assert!(outcome.warning_codes.is_empty());
    }

    #[test]
    fn error_text_comes_from_plain_bodies_and_detail_fields_like_legacy() {
        for (body, expected) in [
            ("<html>Bad gateway</html>", "<html>Bad gateway</html>"),
            (r#"{"detail":"model not loaded"}"#, "model not loaded"),
            (r#"{"detail":[{"msg":"field required"}]}"#, "field required"),
        ] {
            let error = AdapterError::from_response(&JsonResponse {
                status: 502,
                body: body.as_bytes().to_vec(),
                request_id: None,
                retry_after: None,
                content_type: None,
            });
            let Some(AdapterError::Provider(failure)) = error else {
                panic!("provider failure");
            };
            assert_eq!(failure.message.as_deref(), Some(expected));
        }
    }

    #[test]
    fn zai_always_sends_auto_tool_choice_like_legacy_zai_tool_choice() {
        for choice in [
            ToolChoice::Required,
            ToolChoice::Named {
                name: "x".to_owned(),
            },
        ] {
            assert_eq!(
                crate::providers::zai::Zai
                    .tool_choice(&choice, &ProviderConfig::Standard)
                    .expect("choice"),
                Some("auto".into())
            );
        }
    }

    #[test]
    fn user_attachments_go_to_vision_models_as_legacy_multimodal_content() {
        let (context, media) = crate::media::RequestMedia::fixture((true, true));
        let messages = wire_messages(
            &context,
            &crate::providers::openai::OpenAi,
            &ProviderConfig::Standard,
            media.attachments(),
            (true, true),
        )
        .expect("messages");
        let messages = serde_json::to_value(&messages).expect("json");
        assert_eq!(
            messages[1]["content"],
            serde_json::json!([
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID", "detail": "auto"}},
                {"type": "input_audio", "input_audio": {"data": "CQ==", "format": "mp3"}}
            ])
        );
        assert_eq!(messages[2]["content"], "ok");

        let text_only = wire_messages(
            &context,
            &crate::providers::openai::OpenAi,
            &ProviderConfig::Standard,
            media.attachments(),
            (false, false),
        )
        .expect("text-only model keeps the request");
        assert_eq!(
            serde_json::to_value(&text_only).expect("json")[1]["content"],
            "look"
        );
    }
}
