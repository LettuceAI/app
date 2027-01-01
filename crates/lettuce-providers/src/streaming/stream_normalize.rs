use std::collections::{BTreeMap, BTreeSet};

use lettuce_conversations::{
    FinishReason, InferenceCandidate, InferenceOutcome, InferenceUsage, InferenceWarningCode,
    MAX_TOOL_ARGUMENT_BYTES, MessagePart, ProposedToolCall,
};
use lettuce_inference::thinking::{ThinkingSplit, ThinkingTagParser};
use serde_json::Value;

use crate::streaming::stream_framing::StreamRecord;

const MAX_THINKING_SIGNATURE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_CODE_BYTES: usize = 128;
const MAX_ERROR_MESSAGE_BYTES: usize = 2 * 1024;
const MAX_PROVIDER_REPLAY_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamProtocol {
    OpenAi,
    Anthropic,
    Gemini,
    Ollama,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamDelta {
    Text(String),
    Reasoning(String),
}

pub(crate) struct StreamCompletion {
    pub tail: Vec<StreamDelta>,
    pub outcome: InferenceOutcome,
    pub provider_replay: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum StreamNormalizeError {
    #[error("provider stream contains malformed JSON: {reason}")]
    MalformedJson { reason: &'static str },
    #[error("provider stream contains data after its terminal event")]
    DataAfterTerminal,
    #[error("provider stream ended before its terminal event")]
    PrematureEof,
    #[error("provider stream exceeded its {field} limit")]
    OutputTooLarge { field: &'static str },
    #[error("provider returned an in-band error")]
    Provider {
        status: Option<u16>,
        code: Option<String>,
        message: Option<String>,
    },
    #[error("provider stream completed without content")]
    EmptyResponse,
}

#[derive(Debug)]
pub(crate) struct StreamNormalizer {
    protocol: StreamProtocol,
    thinking: ThinkingTagParser,
    text: String,
    reasoning: String,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    web_search_requests: Option<u64>,
    image_tokens: Option<u64>,
    audio_tokens: Option<u64>,
    total_tokens: Option<u64>,
    provider_reported_cost: Option<lettuce_conversations::ProviderReportedCost>,
    finish_reason: FinishReason,
    provider_finish_reason: Option<String>,
    warning_codes: Vec<InferenceWarningCode>,
    provider_request_id: Option<String>,
    provider_response_id: Option<String>,
    openai_tool_calls: BTreeMap<u64, PendingOpenAiToolCall>,
    anthropic_tool_calls: BTreeMap<u64, PendingAnthropicToolCall>,
    anthropic_replay_blocks: BTreeMap<u64, AnthropicReplayBlock>,
    anthropic_server_tool_blocks: BTreeSet<u64>,
    anthropic_unreplayable_block: bool,
    gemini_tool_calls: Vec<ProposedToolCall>,
    gemini_replay_parts: Vec<Value>,
    gemini_replay_bytes: usize,
    ollama_tool_calls: Vec<ProposedToolCall>,
    gemini_has_thought_signature: bool,
    requires_anthropic_tool_calls: bool,
    terminal: bool,
    images: Vec<lettuce_conversations::GeneratedMedia>,
}

#[derive(Debug, Default)]
struct PendingOpenAiToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    arguments_object: Option<Value>,
}

#[derive(Debug)]
struct PendingAnthropicToolCall {
    id: String,
    name: String,
    initial_input: Value,
    partial_json: String,
    closed: bool,
}

#[derive(Debug)]
enum AnthropicReplayBlock {
    Thinking {
        thinking: String,
        signature: String,
        closed: bool,
    },
    RedactedThinking {
        data: String,
        closed: bool,
    },
    Text {
        text: String,
        closed: bool,
    },
    ToolUse,
}

impl StreamNormalizer {
    pub(crate) fn new(protocol: StreamProtocol, provider_request_id: Option<String>) -> Self {
        Self {
            protocol,
            thinking: ThinkingTagParser::default(),
            text: String::new(),
            reasoning: String::new(),
            input_tokens: None,
            cached_input_tokens: None,
            reasoning_tokens: None,
            cache_write_tokens: None,
            web_search_requests: None,
            image_tokens: None,
            audio_tokens: None,
            total_tokens: None,
            provider_reported_cost: None,
            output_tokens: None,
            finish_reason: FinishReason::Stop,
            provider_finish_reason: None,
            warning_codes: Vec::new(),
            provider_request_id,
            provider_response_id: None,
            openai_tool_calls: BTreeMap::new(),
            anthropic_tool_calls: BTreeMap::new(),
            anthropic_replay_blocks: BTreeMap::new(),
            anthropic_server_tool_blocks: BTreeSet::new(),
            anthropic_unreplayable_block: false,
            gemini_tool_calls: Vec::new(),
            gemini_replay_parts: Vec::new(),
            gemini_replay_bytes: 0,
            ollama_tool_calls: Vec::new(),
            gemini_has_thought_signature: false,
            requires_anthropic_tool_calls: false,
            terminal: false,
            images: Vec::new(),
        }
    }

    pub(crate) fn consume(
        &mut self,
        record: &StreamRecord,
    ) -> Result<Vec<StreamDelta>, StreamNormalizeError> {
        if record.data.trim().is_empty() {
            return Ok(Vec::new());
        }
        if self.terminal && self.protocol != StreamProtocol::Gemini {
            return Err(StreamNormalizeError::DataAfterTerminal);
        }
        match self.protocol {
            StreamProtocol::OpenAi => self.consume_openai(record),
            StreamProtocol::Anthropic => self.consume_anthropic(record),
            StreamProtocol::Gemini => self.consume_gemini(record),
            StreamProtocol::Ollama => self.consume_ollama(record),
        }
    }

    pub(crate) fn can_stop_reading(&self) -> bool {
        self.terminal && self.protocol != StreamProtocol::Gemini
    }

    #[cfg(test)]
    pub(crate) fn finish(
        self,
    ) -> Result<(Vec<StreamDelta>, InferenceOutcome), StreamNormalizeError> {
        let completion = self.finish_with_provider_replay()?;
        Ok((completion.tail, completion.outcome))
    }

    pub(crate) fn finish_with_provider_replay(
        mut self,
    ) -> Result<StreamCompletion, StreamNormalizeError> {
        if !self.terminal {
            if self.protocol != StreamProtocol::OpenAi {
                return Err(StreamNormalizeError::PrematureEof);
            }
            if self.provider_finish_reason.is_none() {
                self.push_warning(InferenceWarningCode::ProviderDegraded);
            }
            self.terminal = true;
        }
        let mut tail = Vec::new();
        let split = self.thinking.finish();
        self.append_split(split, &mut tail)?;
        if !self.anthropic_server_tool_blocks.is_empty() {
            return Err(StreamNormalizeError::MalformedJson {
                reason: "finish with provider replay: the stream payload has an unexpected shape",
            });
        }
        let provider_replay = if self.protocol == StreamProtocol::Anthropic
            && !self.anthropic_tool_calls.is_empty()
        {
            self.build_anthropic_replay()?
        } else if self.protocol == StreamProtocol::Gemini
            && self.gemini_has_thought_signature
            && !self.gemini_tool_calls.is_empty()
        {
            Some(
                serde_json::to_vec(&self.gemini_replay_parts)
                    .map_err(|error| { tracing::warn!(%error, "finish with provider replay failed"); StreamNormalizeError::MalformedJson { reason: "finish with provider replay: the stream payload could not be decoded" } })?,
            )
        } else {
            None
        };
        let tool_calls = match self.protocol {
            StreamProtocol::OpenAi => {
                finish_openai_tool_calls(std::mem::take(&mut self.openai_tool_calls))?
            }
            StreamProtocol::Anthropic => {
                finish_anthropic_tool_calls(std::mem::take(&mut self.anthropic_tool_calls))?
            }
            StreamProtocol::Gemini => {
                if self.gemini_tool_calls.len() > 1
                    && self
                        .gemini_tool_calls
                        .iter()
                        .any(|call| call.provider_call_id.is_none())
                {
                    return Err(StreamNormalizeError::MalformedJson {
                        reason: "finish with provider replay: the stream payload has an unexpected shape",
                    });
                }
                std::mem::take(&mut self.gemini_tool_calls)
            }
            StreamProtocol::Ollama => std::mem::take(&mut self.ollama_tool_calls),
        };
        if self.requires_anthropic_tool_calls && tool_calls.is_empty() {
            return Err(StreamNormalizeError::MalformedJson {
                reason: "finish with provider replay: the stream payload has an unexpected shape",
            });
        }
        if self.text.trim().is_empty()
            && self.reasoning.trim().is_empty()
            && tool_calls.is_empty()
            && self.images.is_empty()
            && !self
                .warning_codes
                .contains(&InferenceWarningCode::SafetyTransformed)
            && !self
                .warning_codes
                .contains(&InferenceWarningCode::ProviderDegraded)
        {
            return Err(StreamNormalizeError::EmptyResponse);
        }

        let usage = self.usage();
        let mut parts = Vec::with_capacity(2);
        if !self.reasoning.is_empty() {
            parts.push(MessagePart::ReasoningSummary {
                text: self.reasoning,
            });
        }
        if !self.text.is_empty() {
            parts.push(MessagePart::Text { text: self.text });
        }
        let outcome = InferenceOutcome {
            provider_response_id: self.provider_response_id,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts,
                tool_calls,
                provider_replay: None,
                media: self.images,
            }],
            usage,
            finish_reason: self.finish_reason,
            provider_finish_reason: self.provider_finish_reason,
            provider_request_id: self.provider_request_id,
            warning_codes: self.warning_codes,
        };
        outcome.validate().map_err(|error| {
            tracing::warn!(%error, "finish with provider replay failed");
            StreamNormalizeError::MalformedJson {
                reason: "finish with provider replay: the stream payload could not be decoded",
            }
        })?;
        Ok(StreamCompletion {
            tail,
            outcome,
            provider_replay,
        })
    }

    /// The reply a cancellation keeps: the `text` and `reasoning` that reached
    /// the user and every image received whole, with this stream's usage and
    /// identifiers and without tool calls or provider replay. `None` when
    /// neither visible text nor an image arrived.
    pub(crate) fn cancelled_outcome(
        self,
        text: String,
        reasoning: String,
    ) -> Option<InferenceOutcome> {
        if text.trim().is_empty() && self.images.is_empty() {
            return None;
        }
        let usage = self.usage();
        let mut parts = Vec::with_capacity(2);
        if !reasoning.is_empty() {
            parts.push(MessagePart::ReasoningSummary { text: reasoning });
        }
        if !text.is_empty() {
            parts.push(MessagePart::Text { text });
        }
        let outcome = InferenceOutcome {
            provider_response_id: self.provider_response_id,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts,
                tool_calls: Vec::new(),
                provider_replay: None,
                media: self.images,
            }],
            usage,
            finish_reason: FinishReason::Cancelled,
            provider_finish_reason: None,
            provider_request_id: self.provider_request_id,
            warning_codes: self.warning_codes,
        };
        outcome.validate().ok().map(|()| outcome)
    }

    fn usage(&self) -> Option<InferenceUsage> {
        match (self.input_tokens, self.output_tokens) {
            (Some(input_tokens), Some(output_tokens)) => Some(InferenceUsage {
                provider_reported_cost: self.provider_reported_cost,
                cache_write_tokens: self.cache_write_tokens,
                web_search_requests: self.web_search_requests,
                image_tokens: self.image_tokens,
                audio_tokens: self.audio_tokens,
                total_tokens: self.total_tokens,
                cached_input_tokens: self.cached_input_tokens,
                reasoning_tokens: self.reasoning_tokens,
                input_tokens,
                output_tokens,
            }),
            _ => None,
        }
    }

    fn build_anthropic_replay(&self) -> Result<Option<Vec<u8>>, StreamNormalizeError> {
        let mut has_signed_thinking = false;
        let mut blocks = Vec::with_capacity(self.anthropic_replay_blocks.len());
        for (index, block) in &self.anthropic_replay_blocks {
            let value = match block {
                AnthropicReplayBlock::Thinking {
                    thinking,
                    signature,
                    closed,
                } => {
                    if !closed || thinking.is_empty() || signature.is_empty() {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "build anthropic replay: the stream payload has an unexpected shape",
                        });
                    }
                    has_signed_thinking = true;
                    serde_json::json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": signature,
                    })
                }
                AnthropicReplayBlock::RedactedThinking { data, closed } => {
                    if !closed || data.is_empty() {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "build anthropic replay: the stream payload has an unexpected shape",
                        });
                    }
                    has_signed_thinking = true;
                    serde_json::json!({"type": "redacted_thinking", "data": data})
                }
                AnthropicReplayBlock::Text { text, closed } => {
                    if !closed {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "build anthropic replay: the stream payload has an unexpected shape",
                        });
                    }
                    serde_json::json!({"type": "text", "text": text})
                }
                AnthropicReplayBlock::ToolUse => {
                    let pending = self.anthropic_tool_calls.get(index).ok_or(
                        StreamNormalizeError::MalformedJson {
                            reason: "build anthropic replay: a required value is missing",
                        },
                    )?;
                    if !pending.closed {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "build anthropic replay: the stream payload has an unexpected shape",
                        });
                    }
                    let input = if pending.partial_json.is_empty() {
                        pending.initial_input.clone()
                    } else {
                        serde_json::from_str::<Value>(&pending.partial_json)
                            .map_err(|error| { tracing::warn!(%error, "build anthropic replay failed"); StreamNormalizeError::MalformedJson { reason: "build anthropic replay: the stream payload could not be decoded" } })?
                    };
                    if !input.is_object() {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "build anthropic replay: the stream payload has an unexpected shape",
                        });
                    }
                    serde_json::json!({
                        "type": "tool_use",
                        "id": pending.id,
                        "name": pending.name,
                        "input": input,
                    })
                }
            };
            blocks.push(value);
        }
        if !has_signed_thinking {
            return Ok(None);
        }
        if self.anthropic_unreplayable_block {
            return Err(StreamNormalizeError::MalformedJson {
                reason: "build anthropic replay: the stream payload has an unexpected shape",
            });
        }
        serde_json::to_vec(&blocks).map(Some).map_err(|error| {
            tracing::warn!(%error, "build anthropic replay failed");
            StreamNormalizeError::MalformedJson {
                reason: "build anthropic replay: the stream payload could not be decoded",
            }
        })
    }

    fn update_anthropic_usage(&mut self, usage: &Value) {
        self.input_tokens = token(usage, &["input_tokens"]).or(self.input_tokens);
        self.output_tokens = token(usage, &["output_tokens"]).or(self.output_tokens);
        self.cached_input_tokens =
            token(usage, &["cache_read_input_tokens"]).or(self.cached_input_tokens);
        self.cache_write_tokens =
            token(usage, &["cache_creation_input_tokens"]).or(self.cache_write_tokens);
        self.web_search_requests = usage
            .get("server_tool_use")
            .and_then(|value| token(value, &["web_search_requests"]))
            .or(self.web_search_requests);
    }

    fn consume_openai(
        &mut self,
        record: &StreamRecord,
    ) -> Result<Vec<StreamDelta>, StreamNormalizeError> {
        if record.data.trim() == "[DONE]" {
            if self.provider_finish_reason.is_none() {
                self.push_warning(InferenceWarningCode::ProviderDegraded);
            }
            self.terminal = true;
            return Ok(Vec::new());
        }
        let value = parse_json(&record.data)?;
        if let Some(error) = provider_error(&value) {
            return Err(error);
        }
        if let Some(id) = value.get("id").filter(|id| !id.is_null()) {
            let id = id.as_str().ok_or(StreamNormalizeError::MalformedJson {
                reason: "consume openai: a required value is missing",
            })?;
            if self
                .provider_response_id
                .as_deref()
                .is_some_and(|saved| saved != id)
            {
                return Err(StreamNormalizeError::MalformedJson {
                    reason: "consume openai: the stream payload has an unexpected shape",
                });
            }
            self.provider_response_id = Some(id.to_owned());
        }
        if let Some(usage) = value.get("usage") {
            self.provider_reported_cost = usage
                .as_object()
                .and_then(crate::common::openai_reported_cost)
                .or(self.provider_reported_cost);
            let (cache_write_tokens, web_search_requests) = usage
                .as_object()
                .map(crate::common::openai_usage_extras)
                .unwrap_or_default();
            self.cache_write_tokens = cache_write_tokens.or(self.cache_write_tokens);
            self.web_search_requests = web_search_requests.or(self.web_search_requests);
            let (image_tokens, audio_tokens, total_tokens) = usage
                .as_object()
                .map(crate::common::usage_modalities)
                .unwrap_or_default();
            self.image_tokens = image_tokens.or(self.image_tokens);
            self.audio_tokens = audio_tokens.or(self.audio_tokens);
            self.total_tokens = total_tokens.or(self.total_tokens);
            self.input_tokens =
                token(usage, &["prompt_tokens", "input_tokens"]).or(self.input_tokens);
            let (cached_input_tokens, reasoning_tokens) = usage
                .as_object()
                .map(crate::common::openai_usage_details)
                .unwrap_or_default();
            self.cached_input_tokens = cached_input_tokens.or(self.cached_input_tokens);
            self.reasoning_tokens = reasoning_tokens.or(self.reasoning_tokens);
            self.output_tokens =
                token(usage, &["completion_tokens", "output_tokens"]).or(self.output_tokens);
        }
        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        if choices.len() > 1 {
            return Err(StreamNormalizeError::MalformedJson {
                reason: "consume openai: the stream payload has an unexpected shape",
            });
        }
        let Some(choice) = choices.first() else {
            return Ok(Vec::new());
        };
        if choice
            .get("index")
            .and_then(Value::as_u64)
            .is_some_and(|index| index != 0)
        {
            return Err(StreamNormalizeError::MalformedJson {
                reason: "consume openai: the stream payload has an unexpected shape",
            });
        }
        let delta = choice.get("delta").or_else(|| choice.get("message"));
        let mut deltas = Vec::new();
        if let Some(content) = delta.and_then(|delta| delta.get("content")) {
            let joined;
            let text = match content {
                Value::String(text) => text.as_str(),
                Value::Array(_) => {
                    joined = crate::providers::openai_compatible::content_parts_text(content);
                    &joined
                }
                _ => "",
            };
            let split = self.thinking.feed(text);
            self.append_split(split, &mut deltas)?;
        }
        if let Some(reasoning) = delta.and_then(|delta| {
            delta
                .get("reasoning")
                .and_then(Value::as_str)
                .or_else(|| delta.get("reasoning_content").and_then(Value::as_str))
        }) {
            self.append_reasoning(reasoning, &mut deltas)?;
        }
        if let Some(calls) = delta
            .and_then(|delta| delta.get("tool_calls"))
            .and_then(Value::as_array)
        {
            for call in calls {
                self.append_openai_tool_call(call)?;
            }
        }
        if let Some(images) = delta
            .and_then(|delta| delta.get("images"))
            .and_then(Value::as_array)
            .or_else(|| {
                choice
                    .get("message")
                    .and_then(|message| message.get("images"))
                    .and_then(Value::as_array)
            })
        {
            self.images
                .extend(crate::media::openai_generated_images(images));
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.set_finish_reason(reason, FinishFamily::OpenAi);
        }
        Ok(deltas)
    }

    /// Prefer wire indices, then stable call ids. An argument-only fragment
    /// without either can only continue a single unambiguous pending call.
    fn append_openai_tool_call(&mut self, value: &Value) -> Result<(), StreamNormalizeError> {
        let function = value.get("function");
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let index = match value.get("index").filter(|index| !index.is_null()) {
            Some(index) => index.as_u64().ok_or(StreamNormalizeError::MalformedJson {
                reason: "tool call index is not an unsigned integer",
            })?,
            None => {
                if let Some((index, _)) = self
                    .openai_tool_calls
                    .iter()
                    .find(|(_, pending)| id.is_some() && pending.id.as_deref() == id)
                {
                    *index
                } else if id.is_none()
                    && function
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .is_none_or(|name| name.is_empty())
                {
                    if self.openai_tool_calls.len() != 1 {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "tool fragment has no unambiguous call index or id",
                        });
                    }
                    *self
                        .openai_tool_calls
                        .keys()
                        .next()
                        .expect("one pending call")
                } else {
                    self.openai_tool_calls
                        .keys()
                        .next_back()
                        .copied()
                        .unwrap_or(999)
                        .checked_add(1)
                        .map(|index| index.max(1000))
                        .ok_or(StreamNormalizeError::MalformedJson {
                            reason: "tool call index space is exhausted",
                        })?
                }
            }
        };
        let pending = self.openai_tool_calls.entry(index).or_default();
        merge_fragment(&mut pending.id, id)?;
        if let Some(name) = function
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            let current = pending.name.get_or_insert_with(String::new);
            if current != name {
                if current.len().saturating_add(name.len())
                    > lettuce_conversations::MAX_TOOL_NAME_BYTES
                {
                    return Err(StreamNormalizeError::OutputTooLarge { field: "tool_name" });
                }
                current.push_str(name);
            }
        }
        match function.and_then(|f| f.get("arguments")) {
            Some(Value::String(arguments)) if !arguments.is_empty() => {
                if pending.arguments_object.is_some() {
                    return Err(StreamNormalizeError::MalformedJson {
                        reason: "tool arguments mix object and string fragments",
                    });
                }
                if pending.arguments.len().saturating_add(arguments.len()) > MAX_TOOL_ARGUMENT_BYTES
                {
                    return Err(StreamNormalizeError::OutputTooLarge {
                        field: "tool_arguments",
                    });
                }
                pending.arguments.push_str(arguments);
            }
            Some(arguments @ Value::Object(_)) => {
                if !pending.arguments.is_empty()
                    || pending
                        .arguments_object
                        .as_ref()
                        .is_some_and(|saved| saved != arguments)
                {
                    return Err(StreamNormalizeError::MalformedJson {
                        reason: "tool arguments contain conflicting snapshots",
                    });
                }
                if arguments.to_string().len() > MAX_TOOL_ARGUMENT_BYTES {
                    return Err(StreamNormalizeError::OutputTooLarge {
                        field: "tool_arguments",
                    });
                }
                pending.arguments_object = Some(arguments.clone());
            }
            Some(Value::String(_) | Value::Null) | None => {}
            Some(_) => {
                return Err(StreamNormalizeError::MalformedJson {
                    reason: "tool arguments are neither an object nor a string",
                });
            }
        }
        Ok(())
    }

    fn consume_anthropic(
        &mut self,
        record: &StreamRecord,
    ) -> Result<Vec<StreamDelta>, StreamNormalizeError> {
        let value = parse_json(&record.data)?;
        let json_kind = value.get("type").and_then(Value::as_str);
        if let (Some(event_kind), Some(json_kind)) = (record.event.as_deref(), json_kind)
            && event_kind != json_kind
        {
            return Err(StreamNormalizeError::MalformedJson {
                reason: "consume anthropic: the stream payload has an unexpected shape",
            });
        }
        let kind = record.event.as_deref().or(json_kind);
        if kind == Some("error") {
            return Err(
                provider_error(&value).unwrap_or_else(|| StreamNormalizeError::Provider {
                    status: None,
                    code: Some("anthropic_stream_error".to_owned()),
                    message: None,
                }),
            );
        }
        let mut deltas = Vec::new();
        match kind {
            Some("message_start") => {
                if let Some(usage) = value
                    .get("message")
                    .and_then(|message| message.get("usage"))
                {
                    self.update_anthropic_usage(usage);
                }
            }
            Some("content_block_delta") => {
                let delta = value.get("delta");
                match delta
                    .and_then(|delta| delta.get("type"))
                    .and_then(Value::as_str)
                {
                    Some("text_delta") => {
                        if let Some(text) = delta
                            .and_then(|delta| delta.get("text"))
                            .and_then(Value::as_str)
                        {
                            let split = self.thinking.feed(text);
                            self.append_split(split, &mut deltas)?;
                            if let Some(AnthropicReplayBlock::Text {
                                text: replay_text,
                                closed: false,
                            }) = value
                                .get("index")
                                .and_then(Value::as_u64)
                                .and_then(|index| self.anthropic_replay_blocks.get_mut(&index))
                            {
                                replay_text.push_str(text);
                            }
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(reasoning) = delta
                            .and_then(|delta| delta.get("thinking"))
                            .and_then(Value::as_str)
                        {
                            self.append_reasoning(reasoning, &mut deltas)?;
                            if let Some(AnthropicReplayBlock::Thinking {
                                thinking,
                                closed: false,
                                ..
                            }) = value
                                .get("index")
                                .and_then(Value::as_u64)
                                .and_then(|index| self.anthropic_replay_blocks.get_mut(&index))
                            {
                                thinking.push_str(reasoning);
                            }
                        }
                    }
                    Some("input_json_delta") => {
                        let index = anthropic_index(&value)?;
                        let partial = delta
                            .and_then(|delta| delta.get("partial_json"))
                            .and_then(Value::as_str)
                            .ok_or(StreamNormalizeError::MalformedJson {
                                reason: "consume anthropic: a required value is missing",
                            })?;
                        let Some(pending) = self.anthropic_tool_calls.get_mut(&index) else {
                            return if self.anthropic_server_tool_blocks.contains(&index) {
                                Ok(deltas)
                            } else {
                                Err(StreamNormalizeError::MalformedJson {
                                    reason: "consume anthropic: the stream payload has an unexpected shape",
                                })
                            };
                        };
                        if pending.closed
                            || pending
                                .initial_input
                                .as_object()
                                .is_none_or(|v| !v.is_empty())
                        {
                            return Err(StreamNormalizeError::MalformedJson {
                                reason: "consume anthropic: the stream payload has an unexpected shape",
                            });
                        }
                        if pending.partial_json.len().saturating_add(partial.len())
                            > MAX_TOOL_ARGUMENT_BYTES
                        {
                            return Err(StreamNormalizeError::OutputTooLarge {
                                field: "tool_arguments",
                            });
                        }
                        pending.partial_json.push_str(partial);
                    }
                    Some("signature_delta") => {
                        let signature = delta
                            .and_then(|delta| delta.get("signature"))
                            .and_then(Value::as_str)
                            .ok_or(StreamNormalizeError::MalformedJson {
                                reason: "consume anthropic: a required value is missing",
                            })?;
                        let index = anthropic_index(&value)?;
                        let Some(AnthropicReplayBlock::Thinking {
                            signature: replay_signature,
                            closed: false,
                            ..
                        }) = self.anthropic_replay_blocks.get_mut(&index)
                        else {
                            return Err(StreamNormalizeError::MalformedJson {
                                reason: "consume anthropic: the stream payload has an unexpected shape",
                            });
                        };
                        if replay_signature.len().saturating_add(signature.len())
                            > MAX_THINKING_SIGNATURE_BYTES
                        {
                            return Err(StreamNormalizeError::OutputTooLarge {
                                field: "thinking_signature",
                            });
                        }
                        replay_signature.push_str(signature);
                    }
                    None => {}
                    Some(_) => self.push_warning(InferenceWarningCode::ProviderDegraded),
                }
            }
            Some("message_delta") => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    if reason == "tool_use" {
                        self.requires_anthropic_tool_calls = true;
                    }
                    self.set_finish_reason(reason, FinishFamily::Anthropic);
                }
                if let Some(usage) = value.get("usage") {
                    self.update_anthropic_usage(usage);
                }
            }
            Some("message_stop") => self.terminal = true,
            Some("content_block_start") => {
                let Some(block) = value.get("content_block") else {
                    return Err(StreamNormalizeError::MalformedJson {
                        reason: "consume anthropic: the stream payload has an unexpected shape",
                    });
                };
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let index = anthropic_index(&value)?;
                    if self.anthropic_tool_calls.contains_key(&index)
                        || self.anthropic_server_tool_blocks.contains(&index)
                        || self.anthropic_replay_blocks.contains_key(&index)
                    {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "consume anthropic: the stream payload has an unexpected shape",
                        });
                    }
                    let id = required_nonempty(block, "id")?;
                    let name = required_nonempty(block, "name")?;
                    let initial_input = block
                        .get("input")
                        .cloned()
                        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                    if !initial_input.is_object() {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "consume anthropic: the stream payload has an unexpected shape",
                        });
                    }
                    self.anthropic_tool_calls.insert(
                        index,
                        PendingAnthropicToolCall {
                            id,
                            name,
                            initial_input,
                            partial_json: String::new(),
                            closed: false,
                        },
                    );
                    self.anthropic_replay_blocks
                        .insert(index, AnthropicReplayBlock::ToolUse);
                } else if block.get("type").and_then(Value::as_str) == Some("server_tool_use") {
                    let index = anthropic_index(&value)?;
                    if self.anthropic_tool_calls.contains_key(&index)
                        || !self.anthropic_server_tool_blocks.insert(index)
                    {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "consume anthropic: the stream payload has an unexpected shape",
                        });
                    }
                    self.anthropic_unreplayable_block = true;
                    self.push_warning(InferenceWarningCode::ProviderDegraded);
                } else {
                    let index = anthropic_index(&value)?;
                    if self.anthropic_replay_blocks.contains_key(&index)
                        || self.anthropic_tool_calls.contains_key(&index)
                        || self.anthropic_server_tool_blocks.contains(&index)
                    {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "consume anthropic: the stream payload has an unexpected shape",
                        });
                    }
                    let replay = match block.get("type").and_then(Value::as_str) {
                        Some("thinking") => AnthropicReplayBlock::Thinking {
                            thinking: block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            signature: block
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            closed: false,
                        },
                        Some("redacted_thinking") => AnthropicReplayBlock::RedactedThinking {
                            data: required_nonempty(block, "data")?,
                            closed: false,
                        },
                        Some("text") => AnthropicReplayBlock::Text {
                            text: block
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            closed: false,
                        },
                        Some(_) | None => {
                            self.anthropic_unreplayable_block = true;
                            return Ok(deltas);
                        }
                    };
                    self.anthropic_replay_blocks.insert(index, replay);
                }
            }
            Some("content_block_stop") => {
                let index = anthropic_index(&value)?;
                if let Some(pending) = self.anthropic_tool_calls.get_mut(&index) {
                    if pending.closed {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "consume anthropic: the stream payload has an unexpected shape",
                        });
                    }
                    pending.closed = true;
                } else {
                    self.anthropic_server_tool_blocks.remove(&index);
                    match self.anthropic_replay_blocks.get_mut(&index) {
                        Some(
                            AnthropicReplayBlock::Thinking { closed, .. }
                            | AnthropicReplayBlock::RedactedThinking { closed, .. }
                            | AnthropicReplayBlock::Text { closed, .. },
                        ) if !*closed => {
                            *closed = true;
                        }
                        Some(AnthropicReplayBlock::ToolUse) => {
                            return Err(StreamNormalizeError::MalformedJson {
                                reason: "consume anthropic: the stream payload has an unexpected shape",
                            });
                        }
                        Some(_) => {
                            return Err(StreamNormalizeError::MalformedJson {
                                reason: "consume anthropic: an unrecognised value was received",
                            });
                        }
                        None => {}
                    }
                }
            }
            Some("ping") | None => {}
            Some(_) => {}
        }
        Ok(deltas)
    }

    fn consume_gemini(
        &mut self,
        record: &StreamRecord,
    ) -> Result<Vec<StreamDelta>, StreamNormalizeError> {
        let value = parse_json(&record.data)?;
        if let Some(error) = provider_error(&value) {
            return Err(error);
        }
        if self.terminal
            && (value
                .get("usageMetadata")
                .is_none_or(|usage| !usage.is_object())
                || value.get("promptFeedback").is_some()
                || value
                    .get("candidates")
                    .is_some_and(|candidates| !candidates.as_array().is_some_and(Vec::is_empty)))
        {
            return Err(StreamNormalizeError::DataAfterTerminal);
        }
        if value
            .get("promptFeedback")
            .and_then(|feedback| feedback.get("blockReason"))
            .is_some()
        {
            self.push_warning(InferenceWarningCode::SafetyTransformed);
            self.provider_finish_reason = value
                .get("promptFeedback")
                .and_then(|feedback| feedback.get("blockReason"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            self.terminal = true;
        }
        if let Some(usage) = value.get("usageMetadata") {
            self.input_tokens = token(usage, &["promptTokenCount"]).or(self.input_tokens);
            self.cached_input_tokens =
                token(usage, &["cachedContentTokenCount"]).or(self.cached_input_tokens);
            self.reasoning_tokens = token(usage, &["thoughtsTokenCount"]).or(self.reasoning_tokens);
            self.output_tokens = token(usage, &["candidatesTokenCount"]).or(self.output_tokens);
            let (image_tokens, audio_tokens, total_tokens) = usage
                .as_object()
                .map(crate::common::usage_modalities)
                .unwrap_or_default();
            self.image_tokens = image_tokens.or(self.image_tokens);
            self.audio_tokens = audio_tokens.or(self.audio_tokens);
            self.total_tokens = total_tokens.or(self.total_tokens);
        }
        let mut deltas = Vec::new();
        if let Some(candidate) = value
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
        {
            if let Some(parts) = candidate
                .get("content")
                .and_then(|content| content.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if (part.get("text").is_some() && part.get("functionCall").is_some())
                        || part.get("functionResponse").is_some()
                        || part.get("toolCall").is_some()
                        || part.get("toolResponse").is_some()
                    {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "consume gemini: the stream payload has an unexpected shape",
                        });
                    }
                    if part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .is_some_and(|signature| !signature.is_empty())
                    {
                        self.gemini_has_thought_signature = true;
                    }
                    if part.get("thought").and_then(Value::as_bool) != Some(true)
                        && let Some(image) = part
                            .get("inlineData")
                            .or_else(|| part.get("inline_data"))
                            .and_then(crate::media::gemini_generated_image)
                    {
                        self.images.push(image);
                        continue;
                    }
                    let replay_bytes = serde_json::to_vec(part)
                        .map_err(|error| {
                            tracing::warn!(%error, "consume gemini failed");
                            StreamNormalizeError::MalformedJson {
                                reason: "consume gemini: the stream payload could not be decoded",
                            }
                        })?
                        .len();
                    self.gemini_replay_bytes = self
                        .gemini_replay_bytes
                        .checked_add(replay_bytes)
                        .ok_or(StreamNormalizeError::OutputTooLarge {
                        field: "provider_replay",
                    })?;
                    if self.gemini_replay_bytes > MAX_PROVIDER_REPLAY_BYTES {
                        return Err(StreamNormalizeError::OutputTooLarge {
                            field: "provider_replay",
                        });
                    }
                    self.gemini_replay_parts.push(part.clone());
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if part.get("thought").and_then(Value::as_bool) == Some(true) {
                            self.append_reasoning(text, &mut deltas)?;
                        } else {
                            let split = self.thinking.feed(text);
                            self.append_split(split, &mut deltas)?;
                        }
                    }
                    if let Some(call) = part.get("functionCall") {
                        self.append_gemini_tool_call(call)?;
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                if !self.gemini_tool_calls.is_empty()
                    && !matches!(reason, "STOP" | "FINISH_REASON_UNSPECIFIED")
                {
                    return Err(StreamNormalizeError::MalformedJson {
                        reason: "consume gemini: the stream payload has an unexpected shape",
                    });
                }
                self.set_finish_reason(reason, FinishFamily::Gemini);
                self.terminal = true;
            }
        }
        Ok(deltas)
    }

    fn append_gemini_tool_call(&mut self, call: &Value) -> Result<(), StreamNormalizeError> {
        let name = call
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or(StreamNormalizeError::MalformedJson {
                reason: "append gemini tool call: a required value is missing",
            })?;
        let id = match call.get("id") {
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            Some(_) => {
                return Err(StreamNormalizeError::MalformedJson {
                    reason: "append gemini tool call: an unrecognised value was received",
                });
            }
            None => None,
        };
        let arguments = call
            .get("args")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        if !arguments.is_object()
            || serde_json::to_vec(&arguments)
                .map_err(|error| {
                    tracing::warn!(%error, "append gemini tool call failed");
                    StreamNormalizeError::MalformedJson {
                        reason: "append gemini tool call: the stream payload could not be decoded",
                    }
                })?
                .len()
                > MAX_TOOL_ARGUMENT_BYTES
        {
            return Err(StreamNormalizeError::MalformedJson {
                reason: "append gemini tool call: the stream payload has an unexpected shape",
            });
        }
        self.gemini_tool_calls.push(ProposedToolCall {
            provider_call_id: id,
            name: name.to_owned(),
            arguments,
            raw_arguments: None,
            provider_replay: None,
        });
        Ok(())
    }

    fn consume_ollama(
        &mut self,
        record: &StreamRecord,
    ) -> Result<Vec<StreamDelta>, StreamNormalizeError> {
        let value = parse_json(&record.data)?;
        if let Some(error) = provider_error(&value) {
            return Err(error);
        }
        let mut deltas = Vec::new();
        if let Some(message) = value.get("message") {
            if let Some(text) = message.get("content").and_then(Value::as_str) {
                let split = self.thinking.feed(text);
                self.append_split(split, &mut deltas)?;
            }
            if let Some(reasoning) = ["thinking", "reasoning", "reasoning_content"]
                .into_iter()
                .find_map(|field| message.get(field).and_then(Value::as_str))
            {
                self.append_reasoning(reasoning, &mut deltas)?;
            }
            if let Some(calls) = message.get("tool_calls") {
                let calls = calls
                    .as_array()
                    .ok_or(StreamNormalizeError::MalformedJson {
                        reason: "consume ollama: a required value is missing",
                    })?;
                for call in calls {
                    let function = call.get("function").and_then(Value::as_object).ok_or(
                        StreamNormalizeError::MalformedJson {
                            reason: "consume ollama: a required value is missing",
                        },
                    )?;
                    if call
                        .get("type")
                        .is_some_and(|kind| kind.as_str() != Some("function"))
                    {
                        return Err(StreamNormalizeError::MalformedJson {
                            reason: "consume ollama: the stream payload has an unexpected shape",
                        });
                    }
                    let name = function.get("name").and_then(Value::as_str).ok_or(
                        StreamNormalizeError::MalformedJson {
                            reason: "consume ollama: a required value is missing",
                        },
                    )?;
                    let arguments = function
                        .get("arguments")
                        .filter(|value| value.is_object())
                        .cloned()
                        .ok_or(StreamNormalizeError::MalformedJson {
                            reason: "consume ollama: a required value is missing",
                        })?;
                    let provider_call_id = match call.get("id") {
                        Some(id) => Some(
                            id.as_str()
                                .ok_or(StreamNormalizeError::MalformedJson {
                                    reason: "consume ollama: a required value is missing",
                                })?
                                .to_owned(),
                        ),
                        None => None,
                    };
                    let proposal = ProposedToolCall {
                        provider_call_id,
                        name: name.to_owned(),
                        arguments,
                        raw_arguments: None,
                        provider_replay: None,
                    };
                    proposal.validate().map_err(|error| {
                        tracing::warn!(%error, "consume ollama failed");
                        StreamNormalizeError::MalformedJson {
                            reason: "consume ollama: the stream payload could not be decoded",
                        }
                    })?;
                    self.ollama_tool_calls.push(proposal);
                }
            }
        }
        if value.get("done").and_then(Value::as_bool) == Some(true) {
            self.input_tokens = token(&value, &["prompt_eval_count"]);
            self.output_tokens = token(&value, &["eval_count"]);
            if let Some(reason) = value.get("done_reason").and_then(Value::as_str) {
                self.set_finish_reason(reason, FinishFamily::Ollama);
            }
            self.terminal = true;
        }
        Ok(deltas)
    }

    fn append_split(
        &mut self,
        split: ThinkingSplit,
        deltas: &mut Vec<StreamDelta>,
    ) -> Result<(), StreamNormalizeError> {
        self.append_text(&split.content, deltas)?;
        self.append_reasoning(&split.reasoning, deltas)
    }

    fn append_text(
        &mut self,
        value: &str,
        deltas: &mut Vec<StreamDelta>,
    ) -> Result<(), StreamNormalizeError> {
        self.text.push_str(value);
        if !value.is_empty() {
            deltas.push(StreamDelta::Text(value.to_owned()));
        }
        Ok(())
    }

    fn append_reasoning(
        &mut self,
        value: &str,
        deltas: &mut Vec<StreamDelta>,
    ) -> Result<(), StreamNormalizeError> {
        self.reasoning.push_str(value);
        if !value.is_empty() {
            deltas.push(StreamDelta::Reasoning(value.to_owned()));
        }
        Ok(())
    }

    fn set_finish_reason(&mut self, reason: &str, family: FinishFamily) {
        self.provider_finish_reason = Some(reason.to_owned());
        match family {
            FinishFamily::OpenAi => match reason {
                "stop" => {}
                "length" => self.mark_length(),
                "content_filter" => self.push_warning(InferenceWarningCode::SafetyTransformed),
                "tool_calls" | "function_call" => {}
                _ => self.push_warning(InferenceWarningCode::ProviderDegraded),
            },
            FinishFamily::Anthropic => match reason {
                "end_turn" | "stop_sequence" => {}
                "max_tokens" | "model_context_window_exceeded" => self.mark_length(),
                "refusal" => self.push_warning(InferenceWarningCode::SafetyTransformed),
                "tool_use" => {}
                "pause_turn" => {
                    self.push_warning(InferenceWarningCode::ProviderDegraded);
                }
                _ => self.push_warning(InferenceWarningCode::ProviderDegraded),
            },
            FinishFamily::Gemini => match reason {
                "STOP" | "FINISH_REASON_UNSPECIFIED" => {}
                "MAX_TOKENS" => self.mark_length(),
                "SAFETY"
                | "RECITATION"
                | "LANGUAGE"
                | "BLOCKLIST"
                | "PROHIBITED_CONTENT"
                | "SPII"
                | "IMAGE_SAFETY"
                | "IMAGE_PROHIBITED_CONTENT"
                | "IMAGE_RECITATION"
                | "IMAGE_OTHER"
                | "OTHER" => {
                    self.push_warning(InferenceWarningCode::SafetyTransformed);
                }
                _ => self.push_warning(InferenceWarningCode::ProviderDegraded),
            },
            FinishFamily::Ollama => match reason {
                "stop" => {}
                "length" => self.mark_length(),
                _ => self.push_warning(InferenceWarningCode::ProviderDegraded),
            },
        }
    }

    fn mark_length(&mut self) {
        self.finish_reason = FinishReason::Length;
        self.push_warning(InferenceWarningCode::Truncated);
    }

    fn push_warning(&mut self, warning: InferenceWarningCode) {
        if !self.warning_codes.contains(&warning) {
            self.warning_codes.push(warning);
        }
    }
}

fn merge_fragment(
    target: &mut Option<String>,
    fragment: Option<&str>,
) -> Result<(), StreamNormalizeError> {
    let Some(fragment) = fragment.filter(|fragment| !fragment.is_empty()) else {
        return Ok(());
    };
    match target {
        Some(current) if current != fragment => Err(StreamNormalizeError::MalformedJson {
            reason: "merge fragment: the stream payload has an unexpected shape",
        }),
        Some(_) => Ok(()),
        None => {
            *target = Some(fragment.to_owned());
            Ok(())
        }
    }
}

/// Streamed tool calls: synthesize missing ids and require complete arguments.
fn finish_openai_tool_calls(
    pending: BTreeMap<u64, PendingOpenAiToolCall>,
) -> Result<Vec<ProposedToolCall>, StreamNormalizeError> {
    pending
        .into_values()
        .enumerate()
        .map(|(position, pending)| {
            let (arguments, raw_arguments) = match pending.arguments_object {
                Some(arguments) => (arguments, None),
                None => crate::common::checked_tool_argument_value(Some(Value::String(
                    pending.arguments,
                )))
                .map_err(|_| StreamNormalizeError::MalformedJson {
                    reason: "tool arguments are incomplete or not an object",
                })?,
            };
            let call = ProposedToolCall {
                provider_call_id: Some(
                    pending
                        .id
                        .unwrap_or_else(|| crate::common::synthesized_call_id(position)),
                ),
                name: pending.name.ok_or(StreamNormalizeError::MalformedJson {
                    reason: "finish openai tool calls: a required value is missing",
                })?,
                arguments,
                raw_arguments,
                provider_replay: None,
            };
            call.validate().map_err(|error| {
                tracing::warn!(%error, "finish openai tool calls failed");
                StreamNormalizeError::MalformedJson {
                    reason: "finish openai tool calls: the stream payload could not be decoded",
                }
            })?;
            Ok(call)
        })
        .collect()
}

fn finish_anthropic_tool_calls(
    pending: BTreeMap<u64, PendingAnthropicToolCall>,
) -> Result<Vec<ProposedToolCall>, StreamNormalizeError> {
    pending
        .into_values()
        .map(|pending| {
            if !pending.closed {
                return Err(StreamNormalizeError::MalformedJson { reason: "finish anthropic tool calls: the stream payload has an unexpected shape" });
            }
            let (arguments, raw_arguments) = if pending.partial_json.is_empty() {
                (pending.initial_input, None)
            } else {
                let arguments = serde_json::from_str(&pending.partial_json)
                    .map_err(|error| { tracing::warn!(%error, "finish anthropic tool calls failed"); StreamNormalizeError::MalformedJson { reason: "finish anthropic tool calls: the stream payload could not be decoded" } })?;
                (arguments, Some(pending.partial_json))
            };
            let call = ProposedToolCall {
                provider_call_id: Some(pending.id),
                name: pending.name,
                arguments,
                raw_arguments,
                provider_replay: None,
            };
            call.validate()
                .map_err(|error| { tracing::warn!(%error, "finish anthropic tool calls failed"); StreamNormalizeError::MalformedJson { reason: "finish anthropic tool calls: the stream payload could not be decoded" } })?;
            Ok(call)
        })
        .collect()
}

fn anthropic_index(value: &Value) -> Result<u64, StreamNormalizeError> {
    value
        .get("index")
        .and_then(Value::as_u64)
        .ok_or(StreamNormalizeError::MalformedJson {
            reason: "anthropic index: a required value is missing",
        })
}

fn required_nonempty(value: &Value, field: &str) -> Result<String, StreamNormalizeError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or(StreamNormalizeError::MalformedJson {
            reason: "required nonempty: a required value is missing",
        })
}

#[derive(Debug, Clone, Copy)]
enum FinishFamily {
    OpenAi,
    Anthropic,
    Gemini,
    Ollama,
}

fn parse_json(data: &str) -> Result<Value, StreamNormalizeError> {
    serde_json::from_str(data).map_err(|error| {
        tracing::warn!(%error, "parse json failed");
        StreamNormalizeError::MalformedJson {
            reason: "parse json: the stream payload could not be decoded",
        }
    })
}

fn token(value: &Value, fields: &[&str]) -> Option<u64> {
    fields
        .iter()
        .find_map(|field| value.get(*field).and_then(Value::as_u64))
}

fn provider_error(value: &Value) -> Option<StreamNormalizeError> {
    let error = value.get("error").filter(|error| !error.is_null())?;
    let status = error
        .get("code")
        .and_then(crate::common::value_to_u64)
        .and_then(|status| u16::try_from(status).ok());
    let code = error
        .get("type")
        .or_else(|| error.get("status"))
        .or_else(|| error.get("code"))
        .and_then(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_u64().map(|v| v.to_string()))
        })
        .and_then(|value| bounded(&value, MAX_ERROR_CODE_BYTES));
    let message = error
        .as_str()
        .or_else(|| error.get("message").and_then(Value::as_str))
        .and_then(|value| bounded(value, MAX_ERROR_MESSAGE_BYTES));
    Some(StreamNormalizeError::Provider {
        status,
        code,
        message,
    })
}

fn bounded(value: &str, max_bytes: usize) -> Option<String> {
    let clean: String = value
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        return None;
    }
    let end = clean
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|index| *index <= max_bytes)
        .last()
        .unwrap_or(0);
    Some(
        clean[..clean.len().min(if clean.len() <= max_bytes {
            clean.len()
        } else {
            end
        })]
            .to_owned(),
    )
}

pub(crate) fn split_complete_thinking(text: &str) -> (String, String) {
    let split = lettuce_inference::thinking::split_thinking_tags(text);
    (split.content, split.reasoning)
}

pub(crate) fn merge_complete_reasoning<'a>(
    tagged: String,
    explicit: impl IntoIterator<Item = &'a str>,
) -> String {
    let mut merged = tagged.trim().to_owned();
    for value in explicit {
        let value = value.trim();
        if value.is_empty() || merged == value {
            continue;
        }
        if !merged.is_empty() {
            merged.push_str("\n\n");
        }
        merged.push_str(value);
    }
    merged
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "test fixtures assert exact normalization outcomes"
)]
mod tests {
    use lettuce_conversations::{FinishReason, InferenceWarningCode, MessagePart};

    use super::{StreamDelta, StreamNormalizeError, StreamNormalizer, StreamProtocol};
    use crate::streaming::stream_framing::StreamRecord;

    fn record(data: &str) -> StreamRecord {
        StreamRecord {
            event: None,
            data: data.to_owned(),
        }
    }

    fn event(event: &str, data: &str) -> StreamRecord {
        StreamRecord {
            event: Some(event.to_owned()),
            data: data.to_owned(),
        }
    }

    #[test]
    fn openai_compatible_stream_accepts_the_same_text_parts_as_buffered_replies() {
        let mut stream = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        let deltas = stream
            .consume(&record(
                r#"{"choices":[{"delta":{"content":[{"type":"text","text":"Hello "},{"type":"image_url"},{"text":"data:image/png;base64,AAAA"},{"content":"world"}]},"finish_reason":"stop"}]}"#,
            ))
            .expect("parts");
        assert_eq!(deltas, [StreamDelta::Text("Hello world".into())]);
        assert!(
            stream
                .consume(&record(
                    r#"{"choices":[{"delta":{"content":[{"text":["odd"]}]}}]}"#
                ))
                .expect("unreadable parts are skipped")
                .is_empty()
        );
        stream.consume(&record("[DONE]")).expect("done");
        let (_, outcome) = stream.finish().expect("reply");
        assert_eq!(
            outcome.candidates[0].parts,
            [MessagePart::Text {
                text: "Hello world".into()
            }]
        );
    }

    #[test]
    fn openai_compatible_numeric_string_stream_errors_keep_their_status() {
        let mut stream = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        assert!(matches!(
            stream.consume(&record(
                r#"{"error":{"code":"429","message":"Rate limited"}}"#
            )),
            Err(StreamNormalizeError::Provider {
                status: Some(429),
                ..
            })
        ));
    }

    #[test]
    fn openai_response_identity_survives_omitted_frames_and_rejects_changes() {
        let mut stream = StreamNormalizer::new(StreamProtocol::OpenAi, Some("http-request".into()));
        stream
            .consume(&record(
                r#"{"id":"gen-one","choices":[{"delta":{"content":"ok"}}]}"#,
            ))
            .unwrap();
        stream
            .consume(&record(
                r#"{"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
            ))
            .unwrap();
        stream
            .consume(&record(
                r#"{"id":null,"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            ))
            .unwrap();
        stream.consume(&record("[DONE]")).unwrap();
        let (_, outcome) = stream.finish().unwrap();
        assert_eq!(outcome.provider_response_id.as_deref(), Some("gen-one"));
        assert_eq!(outcome.provider_request_id.as_deref(), Some("http-request"));
        for next in [
            r#"{"id":"gen-other","choices":[]}"#,
            r#"{"id":123,"choices":[]}"#,
        ] {
            let mut stream = StreamNormalizer::new(StreamProtocol::OpenAi, None);
            stream
                .consume(&record(r#"{"id":"gen-one","choices":[]}"#))
                .unwrap();
            assert!(stream.consume(&record(next)).is_err());
        }
    }

    #[test]
    fn openai_partial_usage_frames_preserve_prior_counts_and_replace_explicit_values() {
        let mut stream = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        stream.consume(&record(r#"{"choices":[{"delta":{"content":"ok"}}],"usage":{"prompt_tokens":10,"prompt_tokens_details":{"cached_tokens":4,"cache_write_tokens":3},"server_tool_use":{"web_search_requests":2}}}"#)).unwrap();
        stream.consume(&record(r#"{"choices":[],"usage":{"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":1}}}"#)).unwrap();
        stream
            .consume(&record(r#"{"choices":[],"usage":null}"#))
            .unwrap();
        stream.consume(&record(r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"completion_tokens":6,"prompt_tokens_details":{"cached_tokens":0},"server_tool_use":{"web_search_requests":0}}}"#)).unwrap();
        stream.consume(&record("[DONE]")).unwrap();
        let (_, outcome) = stream.finish().unwrap();
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 6);
        assert_eq!(usage.cached_input_tokens, Some(0));
        assert_eq!(usage.cache_write_tokens, Some(3));
        assert_eq!(usage.reasoning_tokens, Some(1));
        assert_eq!(usage.web_search_requests, Some(0));
    }

    #[test]
    fn openai_preserves_split_thinking_and_usage_only_frames() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, Some("req".to_owned()));
        assert!(
            normalizer
                .consume(&record(
                    r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":0},"completion_tokens_details":{"reasoning_tokens":1}}}"#
                ))
                .unwrap()
                .is_empty()
        );
        assert!(
            normalizer
                .consume(&record(r#"{"choices":[{"delta":{"content":"Hi<th"}}]}"#))
                .unwrap()
                .contains(&StreamDelta::Text("Hi".to_owned()))
        );
        let deltas = normalizer.consume(&record(r#"{"choices":[{"delta":{"content":"ink>secret</think>!","reasoning_content":"native"},"finish_reason":"length"}]}"#)).unwrap();
        assert!(deltas.contains(&StreamDelta::Reasoning("secret".to_owned())));
        assert!(deltas.contains(&StreamDelta::Reasoning("native".to_owned())));
        normalizer.consume(&record("[DONE]")).unwrap();
        let (_, outcome) = normalizer.finish().unwrap();
        assert_eq!(outcome.finish_reason, FinishReason::Length);
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.input_tokens, 3);
        assert_eq!(usage.cached_input_tokens, Some(0));
        assert_eq!(usage.reasoning_tokens, Some(1));
        assert!(
            outcome
                .warning_codes
                .contains(&InferenceWarningCode::Truncated)
        );
        assert_eq!(outcome.candidates[0].parts.len(), 2);
    }

    #[test]
    fn image_outputs_become_candidate_media_and_survive_a_stop() {
        let mut openai = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        openai
            .consume(&record(
                r#"{"choices":[{"delta":{"images":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}},{"image_url":{"url":"https://cdn.example/x.png"}}]},"finish_reason":"stop"}]}"#,
            ))
            .unwrap();
        let (_, outcome) = openai.finish().unwrap();
        assert!(outcome.candidates[0].parts.is_empty());
        assert_eq!(
            outcome.candidates[0].media,
            vec![lettuce_conversations::GeneratedMedia {
                mime_type: "image/png".into(),
                base64_data: "iVBORw0KGgo=".into(),
            }]
        );

        let mut gemini = StreamNormalizer::new(StreamProtocol::Gemini, None);
        let picture = "A".repeat(5 * 1024 * 1024);
        gemini
            .consume(&record(&format!(
                r#"{{"candidates":[{{"content":{{"parts":[{{"text":"Here"}},{{"inlineData":{{"mimeType":"image/jpeg","data":"{picture}"}}}},{{"inlineData":{{"mimeType":"audio/wav","data":"AAAA"}}}},{{"thought":true,"inlineData":{{"mimeType":"image/png","data":"BBBB"}}}}]}}}}]}}"#
            )))
            .unwrap();
        let cancelled = gemini
            .cancelled_outcome(String::new(), String::new())
            .expect("a whole image is kept on stop");
        assert_eq!(cancelled.finish_reason, FinishReason::Cancelled);
        assert!(cancelled.candidates[0].parts.is_empty());
        assert_eq!(cancelled.candidates[0].media.len(), 1);
        assert_eq!(cancelled.candidates[0].media[0].mime_type, "image/jpeg");
        assert_eq!(
            cancelled.candidates[0].media[0].base64_data.len(),
            picture.len()
        );

        let nothing = StreamNormalizer::new(StreamProtocol::Gemini, None);
        assert!(
            nothing
                .cancelled_outcome(String::new(), String::new())
                .is_none()
        );
    }

    #[test]
    fn message_images_back_up_a_delta_without_images() {
        let mut openai = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        openai
            .consume(&record(
                r#"{"choices":[{"delta":{"content":"Here"},"message":{"images":[{"image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}]},"finish_reason":"stop"}]}"#,
            ))
            .unwrap();
        let (_, outcome) = openai.finish().unwrap();
        assert_eq!(outcome.candidates[0].media.len(), 1);
        assert_eq!(outcome.candidates[0].media[0].base64_data, "iVBORw0KGgo=");
    }

    #[test]
    fn a_signed_gemini_image_part_keeps_the_tool_call_replay() {
        let mut gemini = StreamNormalizer::new(StreamProtocol::Gemini, None);
        gemini
            .consume(&record(
                r#"{"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"iVBORw0KGgo="},"thoughtSignature":"image-signature"},{"functionCall":{"id":"call-1","name":"lookup_weather","args":{}}}]},"finishReason":"STOP"}]}"#,
            ))
            .unwrap();
        let completion = gemini.finish_with_provider_replay().unwrap();
        assert_eq!(completion.outcome.candidates[0].media.len(), 1);
        assert_eq!(completion.outcome.candidates[0].tool_calls.len(), 1);
        assert!(completion.provider_replay.is_some());
    }

    #[test]
    fn openai_done_marker_is_optional_like_legacy_sse_decoder() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        normalizer
            .consume(&record(
                r#"{"choices":[{"delta":{"content":"hello"},"finish_reason":"stop"}]}"#,
            ))
            .unwrap();
        let (_, outcome) = normalizer.finish().unwrap();
        assert!(outcome.warning_codes.is_empty());

        let mut unfinished = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        unfinished
            .consume(&record(r#"{"choices":[{"delta":{"content":"hi"}}]}"#))
            .unwrap();
        let (_, outcome) = unfinished.finish().unwrap();
        assert_eq!(
            outcome.warning_codes,
            vec![InferenceWarningCode::ProviderDegraded]
        );

        let mut plain = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        plain
            .consume(&record(
                r#"{"choices":[{"message":{"content":"body"},"finish_reason":"stop"}]}"#,
            ))
            .unwrap();
        assert!(plain.finish().is_ok());
    }

    #[test]
    fn openai_nullable_fields_are_ignored_like_legacy() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        let deltas = normalizer
            .consume(&record(
                r#"{"error":null,"choices":[{"delta":{"content":"a","reasoning":null,"reasoning_content":"why","tool_calls":null}}]}"#,
            ))
            .unwrap();
        assert!(deltas.contains(&StreamDelta::Reasoning("why".to_owned())));
    }

    #[test]
    fn openai_tool_fragments_without_index_id_or_json_are_accepted_like_legacy_sse() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"one","arguments":""}}]}}]}"#)).unwrap();
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"two","arguments":"<parameter=text>hi</parameter>"}}]},"finish_reason":"tool_calls"}]}"#)).unwrap();
        let (_, outcome) = normalizer.finish().unwrap();
        let calls = &outcome.candidates[0].tool_calls;
        assert_eq!(calls[0].name, "two");
        assert_eq!(calls[0].arguments, serde_json::json!({"text": "hi"}));
        assert_eq!(calls[0].provider_call_id.as_deref(), Some("tool_call_1"));
        assert_eq!(calls[1].name, "one");
        assert_eq!(calls[1].arguments, serde_json::json!({}));
        assert_eq!(calls[1].provider_call_id.as_deref(), Some("tool_call_2"));
    }

    #[test]
    fn openai_accumulates_interleaved_tool_calls_by_wire_index() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":7,"id":"call-b","type":"function","function":{"name":"delete_memory","arguments":"{\"id\":"}},{"index":2,"id":"call-a","type":"function","function":{"name":"create_memory","arguments":"{\"content\":"}}]}}]}"#)).unwrap();
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":2,"function":{"arguments":"\"one\"}"}},{"index":7,"function":{"arguments":"\"two\"}"}}]},"finish_reason":"tool_calls"}]}"#)).unwrap();
        normalizer.consume(&record("[DONE]")).unwrap();
        let (_, outcome) = normalizer.finish().unwrap();
        let calls = &outcome.candidates[0].tool_calls;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].provider_call_id.as_deref(), Some("call-a"));
        assert_eq!(calls[0].arguments, serde_json::json!({"content": "one"}));
        assert_eq!(calls[1].provider_call_id.as_deref(), Some("call-b"));
        assert_eq!(calls[1].arguments, serde_json::json!({"id": "two"}));
    }

    #[test]
    fn openrouter_tool_stream_keeps_reasoning_text_and_fragmented_calls_at_byte_boundaries() {
        use crate::streaming::stream_framing::{StreamFormat, StreamFramer};
        let records = [
            r#"{"choices":[{"delta":{"reasoning":"Review the facts."}}]}"#,
            r#"{"choices":[{"delta":{"content":"Çayı hatırlayacağım.\n","tool_calls":[{"index":0,"id":"call-1","function":{"name":"create_","arguments":"{\"text\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"memory","arguments":"\"Çay\",\"category\":\"preference\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ];
        let wire = records
            .iter()
            .map(|data| format!("data: {data}\r\n\r\n"))
            .collect::<String>();
        for chunk_size in [1, 2, 3, 7, 31, wire.len()] {
            let mut framer = StreamFramer::new(StreamFormat::Sse);
            let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
            for chunk in wire.as_bytes().chunks(chunk_size) {
                for record in framer.records(chunk) {
                    normalizer
                        .consume(&record.expect("SSE frame"))
                        .expect("tool delta");
                }
            }
            assert!(framer.finish().expect("complete SSE").is_none());
            let (_, outcome) = normalizer.finish().expect("OpenRouter tool outcome");
            let candidate = &outcome.candidates[0];
            assert!(candidate.provider_replay.is_none());
            assert_eq!(
                candidate.parts,
                vec![
                    MessagePart::ReasoningSummary {
                        text: "Review the facts.".into()
                    },
                    MessagePart::Text {
                        text: "Çayı hatırlayacağım.\n".into()
                    },
                ]
            );
            assert_eq!(candidate.tool_calls[0].name, "create_memory");
            assert_eq!(
                candidate.tool_calls[0].arguments,
                serde_json::json!({"text":"Çay","category":"preference"})
            );
        }
    }

    #[test]
    fn openai_tool_fragments_can_use_stable_ids_or_a_single_pending_call() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"done","arguments":"{"}}]}}]}"#)).unwrap();
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"arguments":"\"summary\":"}}]}}]}"#)).unwrap();
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":null,"arguments":"\"Complete\"}"}}]},"finish_reason":"tool_calls"}]}"#)).unwrap();
        let (_, outcome) = normalizer.finish().expect("unambiguous call");
        assert_eq!(outcome.candidates[0].tool_calls.len(), 1);
        assert_eq!(
            outcome.candidates[0].tool_calls[0].arguments,
            serde_json::json!({"summary":"Complete"})
        );

        let mut ambiguous = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        ambiguous.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"one","arguments":"{"}},{"index":1,"id":"b","function":{"name":"two","arguments":"{"}}]}}]}"#)).unwrap();
        assert!(
            ambiguous
                .consume(&record(
                    r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"}"}}]}}]}"#
                ))
                .is_err()
        );
    }

    #[test]
    fn openai_object_arguments_are_preserved_and_conflicting_shapes_are_rejected() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        normalizer.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"done","arguments":{"summary":"Complete"}}}]},"finish_reason":"tool_calls"}]}"#)).unwrap();
        let (_, outcome) = normalizer.finish().expect("object arguments");
        assert_eq!(
            outcome.candidates[0].tool_calls[0].arguments,
            serde_json::json!({"summary":"Complete"})
        );
        for arguments in [
            serde_json::json!([]),
            serde_json::json!(true),
            serde_json::json!("{\"summary\":"),
        ] {
            let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
            let delta = serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"done","arguments":arguments}}]},"finish_reason":"tool_calls"}]}).to_string();
            if normalizer.consume(&record(&delta)).is_ok() {
                assert!(
                    normalizer.finish().is_err(),
                    "malformed arguments cannot become an empty done"
                );
            }
        }
        let mut mixed = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        mixed.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"done","arguments":{}}}]}}]}"#)).unwrap();
        assert!(mixed.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}"#)).is_err());
    }

    #[test]
    fn openai_rejects_conflicting_or_incomplete_tool_fragments() {
        let mut conflicting = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        conflicting.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"first","function":{"name":"one","arguments":"{"}}]}}]}"#)).unwrap();
        assert!(matches!(
            conflicting
                .consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"second","function":{"arguments":"}"}}]}}]}"#))
                .unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));

        let mut duplicate_id = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        duplicate_id.consume(&record(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"same","function":{"name":"one","arguments":"{}"}},{"index":1,"id":"same","function":{"name":"two","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#)).unwrap();
        duplicate_id.consume(&record("[DONE]")).unwrap();
        assert!(matches!(
            duplicate_id.finish().unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));
    }

    #[test]
    fn openai_stream_rejects_non_primary_or_multiple_choices() {
        let mut non_primary = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        assert!(matches!(
            non_primary
                .consume(&record(
                    r#"{"choices":[{"index":1,"delta":{"content":"wrong"}}]}"#
                ))
                .unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));

        let mut multiple = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        assert!(matches!(multiple
                .consume(&record(
                    r#"{"choices":[{"index":0,"delta":{"content":"one"}},{"index":1,"delta":{"content":"two"}}]}"#
                ))
                .unwrap_err(), StreamNormalizeError::MalformedJson { .. }));
    }

    #[test]
    fn anthropic_uses_event_types_and_cumulative_usage() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        normalizer.consume(&event("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":0,"cache_read_input_tokens":9,"cache_creation_input_tokens":12,"server_tool_use":{"web_search_requests":0}}}}"#)).unwrap();
        assert_eq!(normalizer.consume(&event("content_block_delta", r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"why"}}"#)).unwrap(), vec![StreamDelta::Reasoning("why".to_owned())]);
        normalizer
            .consume(&event(
                "content_block_delta",
                r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"answer"}}"#,
            ))
            .unwrap();
        normalizer.consume(&event("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4,"server_tool_use":{"web_search_requests":1}}}"#)).unwrap();
        normalizer
            .consume(&event("message_stop", r#"{"type":"message_stop"}"#))
            .unwrap();
        let (_, outcome) = normalizer.finish().unwrap();
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.input_tokens, 7);
        assert_eq!(usage.cached_input_tokens, Some(9));
        assert_eq!(usage.cache_write_tokens, Some(12));
        assert_eq!(usage.web_search_requests, Some(1));
        assert_eq!(usage.reasoning_tokens, None);
        assert!(matches!(
            outcome.candidates[0].parts[0],
            MessagePart::ReasoningSummary { .. }
        ));
    }

    #[test]
    fn anthropic_accumulates_tool_input_only_after_block_stop() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        normalizer.consume(&event("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":0}}}"#)).unwrap();
        normalizer.consume(&event("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu-1","name":"create_memory","input":{}}}"#)).unwrap();
        normalizer.consume(&event("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"content\":"}}"#)).unwrap();
        normalizer.consume(&event("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"one\"}"}}"#)).unwrap();
        normalizer
            .consume(&event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":1}"#,
            ))
            .unwrap();
        normalizer.consume(&event("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}"#)).unwrap();
        normalizer
            .consume(&event("message_stop", r#"{"type":"message_stop"}"#))
            .unwrap();

        let (_, outcome) = normalizer.finish().expect("tool outcome");
        let call = &outcome.candidates[0].tool_calls[0];
        assert_eq!(call.provider_call_id.as_deref(), Some("toolu-1"));
        assert_eq!(call.arguments, serde_json::json!({"content": "one"}));
        assert_eq!(call.raw_arguments.as_deref(), Some(r#"{"content":"one"}"#));
        assert!(outcome.warning_codes.is_empty());
        assert_eq!(outcome.usage.unwrap().output_tokens, 4);
    }

    #[test]
    fn anthropic_stream_reconstructs_signed_native_replay_blocks() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        normalizer.consume(&event("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#)).unwrap();
        normalizer.consume(&event("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"why"}}"#)).unwrap();
        normalizer.consume(&event("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"opaque"}}"#)).unwrap();
        normalizer
            .consume(&event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ))
            .unwrap();
        normalizer.consume(&event("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu-1","name":"create_memory","input":{}}}"#)).unwrap();
        normalizer.consume(&event("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"content\":\"one\"}"}}"#)).unwrap();
        normalizer
            .consume(&event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":1}"#,
            ))
            .unwrap();
        normalizer
            .consume(&event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            ))
            .unwrap();
        normalizer
            .consume(&event("message_stop", r#"{"type":"message_stop"}"#))
            .unwrap();

        let completion = normalizer
            .finish_with_provider_replay()
            .expect("signed replay");
        assert_eq!(completion.outcome.candidates[0].tool_calls.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &completion.provider_replay.expect("replay bytes")
            )
            .expect("replay json"),
            serde_json::json!([
                {"type": "thinking", "thinking": "why", "signature": "opaque"},
                {"type": "tool_use", "id": "toolu-1", "name": "create_memory", "input": {"content": "one"}}
            ])
        );
    }

    #[test]
    fn anthropic_rejects_incomplete_or_duplicate_tool_calls() {
        let mut incomplete = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        incomplete.consume(&event("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu-1","name":"x","input":{}}}"#)).unwrap();
        incomplete
            .consume(&event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            ))
            .unwrap();
        incomplete
            .consume(&event("message_stop", r#"{"type":"message_stop"}"#))
            .unwrap();
        assert!(matches!(
            incomplete.finish().unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));

        let mut duplicate = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        for index in [0, 1] {
            duplicate.consume(&event("content_block_start", &format!(r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"tool_use","id":"same","name":"x","input":{{}}}}}}"#))).unwrap();
            duplicate
                .consume(&event(
                    "content_block_stop",
                    &format!(r#"{{"type":"content_block_stop","index":{index}}}"#),
                ))
                .unwrap();
        }
        duplicate
            .consume(&event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            ))
            .unwrap();
        duplicate
            .consume(&event("message_stop", r#"{"type":"message_stop"}"#))
            .unwrap();
        assert!(matches!(
            duplicate.finish().unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));

        let mut mismatched_stop = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        mismatched_stop.consume(&event("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu-1","name":"x","input":{}}}"#)).unwrap();
        mismatched_stop
            .consume(&event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ))
            .unwrap();
        mismatched_stop
            .consume(&event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            ))
            .unwrap();
        mismatched_stop
            .consume(&event("message_stop", r#"{"type":"message_stop"}"#))
            .unwrap();
        assert_eq!(
            mismatched_stop.finish().unwrap().1.candidates[0]
                .tool_calls
                .len(),
            1
        );

        let mut malformed_json = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        malformed_json.consume(&event("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu-1","name":"x","input":{}}}"#)).unwrap();
        malformed_json.consume(&event("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}"#)).unwrap();
        malformed_json
            .consume(&event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ))
            .unwrap();
        malformed_json
            .consume(&event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            ))
            .unwrap();
        malformed_json
            .consume(&event("message_stop", r#"{"type":"message_stop"}"#))
            .unwrap();
        assert!(matches!(
            malformed_json.finish().unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));
    }

    #[test]
    fn anthropic_tracks_any_number_of_server_tool_blocks_like_legacy() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        for index in 0..100 {
            normalizer.consume(&event("content_block_start", &format!(r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"server_tool_use"}}}}"#))).unwrap();
        }
        assert!(matches!(normalizer
                .consume(&event("content_block_start", r#"{"type":"content_block_start","index":7,"content_block":{"type":"server_tool_use"}}"#))
                .unwrap_err(), StreamNormalizeError::MalformedJson { .. }));
    }

    #[test]
    fn openai_streams_more_than_sixty_four_tool_calls_like_legacy() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        for index in 0..100 {
            normalizer
                .consume(&record(&format!(
                    r#"{{"choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":{index},"id":"call_{index}","type":"function","function":{{"name":"lookup","arguments":"{{}}"}}}}]}}}}]}}"#
                )))
                .unwrap();
        }
    }

    #[test]
    fn gemini_uses_only_primary_candidate_and_native_thought_parts() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Gemini, None);
        let deltas = normalizer.consume(&record(r#"{"candidates":[{"content":{"parts":[{"text":"why","thought":true},{"text":"answer"}]},"finishReason":"STOP"},{"content":{"parts":[{"text":"ignored"}]}}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":1,"cachedContentTokenCount":0,"thoughtsTokenCount":3}}"#)).unwrap();
        assert!(deltas.contains(&StreamDelta::Reasoning("why".to_owned())));
        assert!(!deltas.contains(&StreamDelta::Text("ignored".to_owned())));
        let (_, outcome) = normalizer.finish().unwrap();
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.output_tokens, 1);
        assert_eq!(usage.cached_input_tokens, Some(0));
        assert_eq!(usage.reasoning_tokens, Some(3));
        assert_eq!(usage.total_tokens, None);
        assert_eq!(usage.audio_tokens, None);

        let mut audio = StreamNormalizer::new(StreamProtocol::Gemini, None);
        audio.consume(&record(r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":1,"totalTokenCount":3}}"#)).unwrap();
        audio.consume(&record(r#"{"candidates":[{"content":{"parts":[{"text":"!"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":2,"totalTokenCount":9,"candidatesTokensDetails":[{"modality":"AUDIO","tokenCount":6}]}}"#)).unwrap();
        let (_, outcome) = audio.finish().unwrap();
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.total_tokens, Some(9));
        assert_eq!(usage.audio_tokens, Some(6));
        assert_eq!(usage.image_tokens, None);
    }

    #[test]
    fn gemini_collects_unsigned_native_calls_across_chunks() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Gemini, None);
        normalizer.consume(&record(r#"{"candidates":[{"content":{"parts":[{"text":"checking"},{"functionCall":{"id":"call-1","name":"lookup_weather","args":{"city":"Paris"}}}]}}]}"#)).unwrap();
        normalizer.consume(&record(r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"call-2","name":"lookup_weather","args":{"city":"London"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}}"#)).unwrap();
        let (_, outcome) = normalizer.finish().expect("tool outcome");
        let calls = &outcome.candidates[0].tool_calls;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].provider_call_id.as_deref(), Some("call-1"));
        assert_eq!(calls[1].provider_call_id.as_deref(), Some("call-2"));
        assert_eq!(calls[1].arguments, serde_json::json!({"city":"London"}));
    }

    #[test]
    fn gemini_preserves_signed_parts_and_rejects_malformed_stream_calls() {
        let mut signed = StreamNormalizer::new(StreamProtocol::Gemini, None);
        signed.consume(&record(r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"call-1","name":"lookup_weather","args":{}},"thoughtSignature":"opaque"}]},"finishReason":"STOP"}]}"#)).unwrap();
        let completion = signed
            .finish_with_provider_replay()
            .expect("signed completion");
        assert_eq!(completion.outcome.candidates[0].tool_calls.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &completion.provider_replay.expect("signed replay")
            )
            .expect("replay json"),
            serde_json::json!([{
                "functionCall": {"id": "call-1", "name": "lookup_weather", "args": {}},
                "thoughtSignature": "opaque"
            }])
        );

        let mut malformed = StreamNormalizer::new(StreamProtocol::Gemini, None);
        assert!(matches!(malformed
                .consume(&record(
                    r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"lookup_weather","args":[]}}]}}]}"#,
                ))
                .unwrap_err(), StreamNormalizeError::MalformedJson { .. }));

        let mut incompatible = StreamNormalizer::new(StreamProtocol::Gemini, None);
        assert!(matches!(incompatible
                .consume(&record(r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"lookup_weather","args":{}}}]},"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#))
                .unwrap_err(), StreamNormalizeError::MalformedJson { .. }));

        let mut ambiguous = StreamNormalizer::new(StreamProtocol::Gemini, None);
        ambiguous.consume(&record(r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"call-1","name":"lookup_weather","args":{}}},{"functionCall":{"name":"lookup_weather","args":{}}}]},"finishReason":"STOP"}]}"#)).unwrap();
        assert!(matches!(
            ambiguous.finish().unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));
    }

    #[test]
    fn gemini_prompt_block_is_a_terminal_safety_outcome() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Gemini, None);
        normalizer
            .consume(&record(r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#))
            .unwrap();
        let (_, outcome) = normalizer.finish().expect("safety outcome");
        assert!(
            outcome
                .warning_codes
                .contains(&InferenceWarningCode::SafetyTransformed)
        );
    }

    #[test]
    fn anthropic_rejects_mismatched_sse_and_json_event_types() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Anthropic, None);
        assert!(matches!(normalizer
                .consume(&event(
                    "message_stop",
                    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"wrong"}}"#,
                ))
                .expect_err("mismatch must fail"), StreamNormalizeError::MalformedJson { .. }));
    }

    #[test]
    fn ollama_requires_done_and_preserves_whitespace() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Ollama, None);
        normalizer
            .consume(&record(
                r#"{"message":{"content":"hello","thinking":"step"},"done":false}"#,
            ))
            .unwrap();
        normalizer.consume(&record(r#"{"message":{"content":" world","thinking":" two"},"done":true,"done_reason":"stop","prompt_eval_count":8,"eval_count":3}"#)).unwrap();
        let (_, outcome) = normalizer.finish().unwrap();
        assert!(
            matches!(&outcome.candidates[0].parts[1], MessagePart::Text { text } if text == "hello world")
        );
    }

    #[test]
    fn ollama_accumulates_atomic_tool_calls_across_ndjson_chunks() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Ollama, None);
        normalizer.consume(&record(r#"{"message":{"thinking":"step","tool_calls":[{"function":{"index":0,"name":"lookup_weather","arguments":{"city":"Paris"}}}]},"done":false}"#)).unwrap();
        normalizer.consume(&record(r#"{"message":{"content":"checking","tool_calls":[{"id":"call-2","type":"function","function":{"index":1,"name":"lookup_weather","arguments":{"city":"London"}}}]},"done":true,"done_reason":"stop"}"#)).unwrap();
        let (_, outcome) = normalizer.finish().expect("tool outcome");
        let calls = &outcome.candidates[0].tool_calls;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].provider_call_id, None);
        assert_eq!(calls[1].provider_call_id.as_deref(), Some("call-2"));
        assert_eq!(calls[1].arguments, serde_json::json!({"city":"London"}));

        let mut malformed = StreamNormalizer::new(StreamProtocol::Ollama, None);
        assert!(matches!(malformed.consume(&record(r#"{"message":{"tool_calls":[{"function":{"name":"lookup","arguments":[]}}]},"done":true}"#)).unwrap_err(), StreamNormalizeError::MalformedJson { .. }));
    }

    #[test]
    fn malformed_json_and_data_after_terminal_are_errors() {
        let mut malformed = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        assert!(matches!(
            malformed.consume(&record("{")).unwrap_err(),
            StreamNormalizeError::MalformedJson { .. }
        ));

        let mut done = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        done.consume(&record("[DONE]")).unwrap();
        assert_eq!(
            done.consume(&record("[DONE]")).unwrap_err(),
            StreamNormalizeError::DataAfterTerminal
        );
    }

    #[test]
    fn in_band_errors_are_bounded_and_terminal() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Gemini, None);
        let error = normalizer
            .consume(&record(&format!(
                r#"{{"error":{{"code":400,"status":"BAD_REQUEST","message":"{}"}}}}"#,
                "x".repeat(3000)
            )))
            .unwrap_err();
        let StreamNormalizeError::Provider {
            status,
            code,
            message,
        } = error
        else {
            panic!("provider error expected")
        };
        assert_eq!(status, Some(400));
        assert_eq!(code.as_deref(), Some("BAD_REQUEST"));
        assert!(message.unwrap().len() <= 2048);
    }

    #[test]
    fn gemini_usage_trailers_preserve_earlier_counts_and_reject_more_content() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Gemini, None);
        normalizer.consume(&record(r#"{"candidates":[{"content":{"parts":[{"text":"answer"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"thoughtsTokenCount":3}}"#)).unwrap();
        assert!(!normalizer.can_stop_reading());
        normalizer
            .consume(&record(
                r#"{"usageMetadata":{"candidatesTokenCount":2,"totalTokenCount":9}}"#,
            ))
            .unwrap();
        assert_eq!(
            normalizer.consume(&record(
                r#"{"candidates":[{"content":{"parts":[{"text":"duplicate"}]}}]}"#
            )),
            Err(StreamNormalizeError::DataAfterTerminal)
        );
        let (_, outcome) = normalizer.finish().unwrap();
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.input_tokens, 4);
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.reasoning_tokens, Some(3));
        assert_eq!(usage.total_tokens, Some(9));
    }

    #[test]
    fn gemini_usage_trailers_do_not_hide_provider_errors() {
        let mut normalizer = StreamNormalizer::new(StreamProtocol::Gemini, None);
        normalizer.consume(&record(r#"{"candidates":[{"content":{"parts":[{"text":"answer"}]},"finishReason":"STOP"}]}"#)).unwrap();
        assert!(matches!(
            normalizer.consume(&record(r#"{"error":{"code":503,"message":"unavailable"}}"#)),
            Err(StreamNormalizeError::Provider {
                status: Some(503),
                ..
            })
        ));
    }

    #[test]
    fn every_provider_family_preserves_unicode_and_json_escapes_at_every_byte_split() {
        use crate::streaming::stream_framing::{StreamFormat, StreamFramer};
        let expected = "İıŞşĞğÖöÜüÇç 漢字 한글 العربية हिन्दी e\u{301} 👩🏽‍💻 🥬 𐍈\n\r\n\t\u{0} \\\"";
        let fixtures = [
            (StreamProtocol::OpenAi, StreamFormat::Sse, serde_json::json!({
                "choices": [{"delta": {"content": expected}, "finish_reason": "stop"}]
            }).to_string(), "data: [DONE]\n\n"),
            (StreamProtocol::Anthropic, StreamFormat::Sse, serde_json::json!({
                "type": "content_block_delta", "delta": {"type": "text_delta", "text": expected}
            }).to_string(), "data: {\"type\":\"message_stop\"}\n\n"),
            (StreamProtocol::Gemini, StreamFormat::Sse, serde_json::json!({
                "candidates": [{"content": {"parts": [{"text": expected}]}, "finishReason": "STOP"}]
            }).to_string(), ""),
            (StreamProtocol::Ollama, StreamFormat::Ndjson, serde_json::json!({
                "message": {"content": expected}, "done": true
            }).to_string(), ""),
        ];
        for (protocol, format, payload, tail) in fixtures {
            let wire = match format {
                StreamFormat::Sse => format!("data: {payload}\n\n{tail}"),
                StreamFormat::Ndjson => format!("{payload}\n"),
            };
            for split in 0..=wire.len() {
                let mut framer = StreamFramer::new(format);
                let mut normalizer = StreamNormalizer::new(protocol, None);
                let mut emitted = String::new();
                for chunk in [&wire.as_bytes()[..split], &wire.as_bytes()[split..]] {
                    for record in framer.records(chunk) {
                        for delta in normalizer.consume(&record.unwrap()).unwrap() {
                            if let StreamDelta::Text(text) = delta {
                                emitted.push_str(&text);
                            }
                        }
                    }
                }
                let (tail, outcome) = normalizer.finish().unwrap();
                for delta in tail {
                    if let StreamDelta::Text(text) = delta {
                        emitted.push_str(&text);
                    }
                }
                assert_eq!(emitted, expected, "{protocol:?}, split {split}");
                assert_eq!(
                    outcome.candidates[0].parts,
                    vec![MessagePart::Text {
                        text: expected.to_owned(),
                    }],
                    "{protocol:?}, split {split}"
                );
            }
        }
        let mut normalizer = StreamNormalizer::new(StreamProtocol::OpenAi, None);
        let deltas = normalizer.consume(&record(r#"{"choices":[{"delta":{"content":"\u0130\u6f22\ud83d\udc69\ud83c\udffd\u200d\ud83d\udcbb"}}]}"#)).unwrap();
        assert_eq!(deltas, vec![StreamDelta::Text("İ漢👩🏽‍💻".to_owned())]);
    }
}
