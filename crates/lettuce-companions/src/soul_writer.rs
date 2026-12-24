use std::collections::HashSet;

use lettuce_conversations::{
    ProposedToolCall, ResolvedInferenceProfile, ToolChoice, ToolDefinition, ToolRequest,
};
use lettuce_types::{JobId, PromptDocumentId, RequestId, Revision, TimestampMillis};
use quick_xml::Reader;
use quick_xml::escape::{resolve_xml_entity, unescape};
use quick_xml::events::{BytesRef, Event};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const SET_IDENTITY_TOOL_NAME: &str = "set_identity";
pub const SET_AUTHORED_FACTS_TOOL_NAME: &str = "set_authored_facts";
pub const SET_REGULATION_STYLE_TOOL_NAME: &str = "set_regulation_style";
pub const SET_RELATIONSHIP_DEFAULTS_TOOL_NAME: &str = "set_relationship_defaults";
pub const SOUL_WRITER_DONE_TOOL_NAME: &str = "done";
pub const SOUL_WRITER_FINAL_INSTRUCTION_KEY: &str = "soul_writer_instruction";
pub const SOUL_WRITER_TOOL_TEXT_KEYS: [&str; 5] = [
    "soul_writer_set_identity_tool",
    "soul_writer_set_authored_facts_tool",
    "soul_writer_set_regulation_style_tool",
    "soul_writer_set_relationship_defaults_tool",
    "soul_writer_done_tool",
];

const TEXT_FIELDS: &[&str] = &[
    "essence",
    "traits",
    "backstory",
    "appearance",
    "goals",
    "likes",
    "voice",
    "relationalStyle",
    "vulnerabilities",
    "fears",
    "habits",
    "boundaries",
];

/// The four regulation settings, each with its choices and the one a new draft starts with.
const REGULATION_STYLE_CHOICES: &[(&str, &[&str], &str)] = &[
    ("emotionRegulation", &["fast", "medium", "slow"], "medium"),
    (
        "emotionality",
        &["even", "standard", "spirited"],
        "standard",
    ),
    (
        "conflictBehavior",
        &["stand_ground", "standard", "diplomatic"],
        "standard",
    ),
    ("openness", &["standard", "vocal"], "standard"),
];

const RELATIONSHIP_DEFAULTS_FIELDS: &[&str] = &["closeness", "trust", "affection", "tension"];
const RELATIONSHIP_BIPOLAR_FIELDS: &[&str] = &["closeness", "trust", "affection"];
const SOUL_OPERATION_NAMES: &[&str] = &[
    SET_IDENTITY_TOOL_NAME,
    SET_AUTHORED_FACTS_TOOL_NAME,
    SET_REGULATION_STYLE_TOOL_NAME,
    SET_RELATIONSHIP_DEFAULTS_TOOL_NAME,
    SOUL_WRITER_DONE_TOOL_NAME,
];
const SOUL_OPERATION_ROOTS: &[&str] = &["soul_ops", "operations"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoulWriterFallbackFormat {
    Json,
    Xml,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoulWriterProfileTarget {
    Primary,
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoulWriterPromptValues {
    pub character_name: String,
    pub character_definition: String,
    pub character_description: String,
    pub opening_context: String,
    pub current_soul: String,
    pub user_notes: String,
    pub final_instruction: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SoulWriterReduction {
    pub draft: Value,
    pub results: Vec<Value>,
    pub completed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulWriterRun {
    pub request_id: RequestId,
    pub job_id: JobId,
    pub primary_profile: ResolvedInferenceProfile,
    pub fallback_profile: Option<ResolvedInferenceProfile>,
    pub prompt_id: PromptDocumentId,
    pub prompt_name: String,
    pub prompt_revision: Revision,
    pub prompt_values: SoulWriterPromptValues,
    pub starting_draft: Value,
    pub fallback_format: SoulWriterFallbackFormat,
    pub created_at: TimestampMillis,
    pub rounds: Vec<CompanionSoulWriterRoundCheckpoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulWriterRoundCheckpoint {
    #[serde(default)]
    pub usage: Option<lettuce_conversations::InferenceUsage>,
    #[serde(default)]
    pub fallback_usage: Option<lettuce_conversations::InferenceUsage>,
    pub ordinal: u32,
    pub profile_target: SoulWriterProfileTarget,
    pub calls: Vec<ProposedToolCall>,
    pub resulting_draft: Value,
    pub completed: bool,
    pub reduced_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompanionSoulWriterRunRepositoryError {
    #[error("companion Soul-writer run was not found")]
    NotFound,
    #[error("companion Soul-writer run conflicts with durable state")]
    Conflict,
    #[error("companion Soul-writer run is invalid: {reason}")]
    Invalid { reason: &'static str },
    #[error("companion Soul-writer run storage failed: {reason}")]
    Failure { reason: String },
    #[error("companion Soul-writer run storage is corrupt: {reason}")]
    Corrupt { reason: String },
}

pub trait CompanionSoulWriterRunRepository: Send + Sync {
    fn admit_companion_soul_writer_run(
        &self,
        run: CompanionSoulWriterRun,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError>;

    fn load_companion_soul_writer_run(
        &self,
        request_id: RequestId,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError>;

    fn commit_companion_soul_writer_round(
        &self,
        request_id: RequestId,
        checkpoint: CompanionSoulWriterRoundCheckpoint,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError>;
    fn commit_companion_soul_writer_round_for_job_attempt(
        &self,
        request_id: RequestId,
        checkpoint: CompanionSoulWriterRoundCheckpoint,
        _job_attempt: Option<u32>,
    ) -> Result<CompanionSoulWriterRun, CompanionSoulWriterRunRepositoryError> {
        self.commit_companion_soul_writer_round(request_id, checkpoint)
    }
}

/// The regulation sliders of older versions that live on, each with the choice it became.
const OLDER_REGULATION_SLIDERS: [(&str, &str); 4] = [
    ("recoverySpeed", "emotionRegulation"),
    ("volatility", "emotionality"),
    ("conflictAvoidance", "conflictBehavior"),
    ("emotionalTransparency", "openness"),
];

// Drafts of older versions carry baseline emotions and regulation sliders as numbers.
fn is_older_draft(draft: &Value) -> bool {
    draft.get("soul").is_some_and(|soul| {
        soul.get("baselineAffect").is_some()
            || soul
                .get("regulationStyle")
                .and_then(Value::as_object)
                .is_some_and(|style| style.values().any(Value::is_number))
    })
}

// Names the choice for every slider present, the way stored characters were translated.
fn choices_from_sliders(style: &mut Map<String, Value>) {
    let slider = |index: usize| {
        style
            .get(OLDER_REGULATION_SLIDERS[index].0)
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.trim().parse().ok())
            })
            .filter(|value| value.is_finite())
    };
    let sliders = [slider(0), slider(1), slider(2), slider(3)];
    let translated = crate::RegulationStyle::from_sliders(
        sliders[0].unwrap_or_default(),
        sliders[1].unwrap_or_default(),
        sliders[2].unwrap_or_default(),
        sliders[3].unwrap_or_default(),
    );
    let choices = [
        json!(translated.emotion_regulation),
        json!(translated.emotionality),
        json!(translated.conflict_behavior),
        json!(translated.openness),
    ];
    for (((_, choice), value), slider) in OLDER_REGULATION_SLIDERS.iter().zip(choices).zip(sliders)
    {
        if slider.is_some() && !style.get(*choice).is_some_and(Value::is_string) {
            style.insert((*choice).to_owned(), value);
        }
    }
}

/// Carries a run an older version stored over to today's draft: sliders become choices, baseline emotions are dropped and every round's draft follows from its calls again.
pub fn carry_over_older_soul_writer_run(
    starting_draft: &mut Value,
    rounds: &mut [CompanionSoulWriterRoundCheckpoint],
) {
    if !std::iter::once(&*starting_draft)
        .chain(rounds.iter().map(|round| &round.resulting_draft))
        .any(is_older_draft)
    {
        return;
    }
    if let Some(style) = starting_draft
        .pointer_mut("/soul/regulationStyle")
        .and_then(Value::as_object_mut)
    {
        choices_from_sliders(style);
    }
    *starting_draft = normalize_soul_writer_draft(Some(starting_draft));
    let mut draft = starting_draft.clone();
    let mut fallback_started = false;
    for round in rounds {
        for call in &mut round.calls {
            if call.name == SET_REGULATION_STYLE_TOOL_NAME
                && let Some(arguments) = call.arguments.as_object_mut()
            {
                choices_from_sliders(arguments);
            }
        }
        if round.profile_target == SoulWriterProfileTarget::Fallback && !fallback_started {
            draft = starting_draft.clone();
            fallback_started = true;
        }
        draft = reduce_soul_writer_calls(Some(&draft), &round.calls, round.reduced_at).draft;
        round.resulting_draft = draft.clone();
    }
}

impl CompanionSoulWriterRun {
    /// The run as today's rules read it; one stored by an older version is carried over, any other stays as it is.
    #[must_use]
    pub fn carried_over(mut self) -> Self {
        carry_over_older_soul_writer_run(&mut self.starting_draft, &mut self.rounds);
        self
    }

    pub fn validate(&self) -> Result<(), CompanionSoulWriterRunRepositoryError> {
        if self.prompt_revision.get() == 0 {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "prompt revision is zero",
            });
        }
        if self.prompt_name.trim().is_empty() {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "prompt name is blank",
            });
        }
        if self.prompt_values.character_name.trim().is_empty() {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "character name is blank",
            });
        }
        if !self.starting_draft.is_object() {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "starting draft is not a JSON object",
            });
        }
        if normalize_soul_writer_draft(Some(&self.starting_draft)) != self.starting_draft {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "starting draft is not normalized",
            });
        }
        if self.created_at.get() < 0 {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "creation time is negative",
            });
        }
        if self.rounds.len() > 8 {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "run has more than eight rounds",
            });
        }
        if self
            .rounds
            .iter()
            .take(self.rounds.len().saturating_sub(1))
            .any(|round| round.completed)
        {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "a round before the last one is already completed",
            });
        }
        let mut draft = self.starting_draft.clone();
        let mut fallback_started = false;
        for (index, round) in self.rounds.iter().enumerate() {
            round.validate(index as u32)?;
            if round.profile_target == SoulWriterProfileTarget::Fallback {
                if self.fallback_profile.is_none() {
                    return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                        reason: "fallback round has no fallback profile",
                    });
                }
                if !fallback_started {
                    draft = self.starting_draft.clone();
                }
                fallback_started = true;
            } else if fallback_started {
                return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                    reason: "primary round follows a fallback round",
                });
            }
            let reduction = reduce_soul_writer_calls(Some(&draft), &round.calls, round.reduced_at);
            if reduction.draft != round.resulting_draft {
                return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                    reason: "round draft differs from its reduced calls",
                });
            }
            if reduction.completed != round.completed {
                return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                    reason: "round completion differs from its reduced calls",
                });
            }
            draft = reduction.draft;
        }
        Ok(())
    }
}

/// Catalog key of the structured fallback format prompt.
#[must_use]
pub const fn soul_writer_fallback_prompt_key(format: SoulWriterFallbackFormat) -> &'static str {
    match format {
        SoulWriterFallbackFormat::Json => "soul_writer_fallback_json",
        SoulWriterFallbackFormat::Xml => "soul_writer_fallback_xml",
    }
}

/// Catalog key of the authored-facts addendum to the fallback prompt.
#[must_use]
pub const fn soul_writer_fact_fallback_prompt_key(
    format: SoulWriterFallbackFormat,
) -> &'static str {
    match format {
        SoulWriterFallbackFormat::Json => "soul_writer_fact_fallback_json",
        SoulWriterFallbackFormat::Xml => "soul_writer_fact_fallback_xml",
    }
}

/// Whether `name` is one of the Soul-writer operations.
#[must_use]
pub fn is_soul_writer_operation(name: &str) -> bool {
    SOUL_OPERATION_NAMES.contains(&name)
}

impl CompanionSoulWriterRoundCheckpoint {
    fn validate(&self, expected_ordinal: u32) -> Result<(), CompanionSoulWriterRunRepositoryError> {
        if self.ordinal != expected_ordinal {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "round ordinal is not sequential",
            });
        }
        if self.calls.iter().any(|call| call.validate().is_err()) {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "a round tool call failed validation",
            });
        }
        if !self.resulting_draft.is_object() {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "round resulting draft is not a JSON object",
            });
        }
        if self.reduced_at.get() < 0 {
            return Err(CompanionSoulWriterRunRepositoryError::Invalid {
                reason: "round reduction time is negative",
            });
        }
        Ok(())
    }
}

/// Catalog text the Soul-writer values are frozen with at admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoulWriterPromptText {
    pub not_provided: String,
    pub no_direction: String,
    pub final_instruction: String,
}

#[must_use]
pub fn soul_writer_prompt_values(
    character_name: &str,
    character_definition: Option<&str>,
    character_description: Option<&str>,
    opening_context: Option<&str>,
    current_soul: Option<&Value>,
    user_notes: Option<&str>,
    text: &SoulWriterPromptText,
) -> SoulWriterPromptValues {
    SoulWriterPromptValues {
        character_name: character_name.trim().to_owned(),
        character_definition: nonblank_or(character_definition, &text.not_provided),
        character_description: nonblank_or(character_description, &text.not_provided),
        opening_context: nonblank_or(opening_context, &text.not_provided),
        current_soul: current_soul
            .map(|value| serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned()))
            .unwrap_or_else(|| "{}".to_owned()),
        user_notes: nonblank_or(user_notes, &text.no_direction),
        final_instruction: text.final_instruction.clone(),
    }
}

fn nonblank_or(value: Option<&str>, fallback: &str) -> String {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

pub fn parse_soul_writer_fallback_calls(
    raw: &str,
    format: SoulWriterFallbackFormat,
) -> Result<Vec<ProposedToolCall>, String> {
    match format {
        SoulWriterFallbackFormat::Json => parse_fallback_json(raw),
        SoulWriterFallbackFormat::Xml => parse_fallback_xml(raw),
    }
}

fn normalize_structured_fallback_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("```") {
        let mut lines = trimmed.lines();
        let _ = lines.next();
        let mut body = lines.collect::<Vec<_>>();
        if body.last().is_some_and(|line| line.trim() == "```") {
            body.pop();
        }
        return body.join("\n").trim().to_owned();
    }
    trimmed.to_owned()
}

fn extract_json_snippet(raw: &str) -> Option<&str> {
    let mut start = None;
    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    for (index, character) in raw.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if character == '\\' {
                escape = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '{' | '[' => {
                if start.is_none() {
                    start = Some(index);
                }
                stack.push(character);
            }
            '}' => {
                if stack.pop() != Some('{') {
                    return None;
                }
                if stack.is_empty() {
                    return start.map(|start| &raw[start..=index]);
                }
            }
            ']' => {
                if stack.pop() != Some('[') {
                    return None;
                }
                if stack.is_empty() {
                    return start.map(|start| &raw[start..=index]);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_fallback_json(raw: &str) -> Result<Vec<ProposedToolCall>, String> {
    let normalized = normalize_structured_fallback_text(raw);
    let snippet = extract_json_snippet(&normalized).unwrap_or(&normalized);
    let value: Value = serde_json::from_str(snippet)
        .map_err(|error| format!("fallback JSON parse error: {error}"))?;
    let operations = match &value {
        Value::Array(items) => items.clone(),
        Value::Object(map) => map
            .get("operations")
            .or_else(|| map.get("ops"))
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| "fallback JSON missing operations array".to_owned())?,
        _ => return Err("fallback JSON must be object or array".to_owned()),
    };
    operations
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let Some(object) = item.as_object() else {
                return Ok(None);
            };
            let name = match object
                .get("name")
                .or_else(|| object.get("tool"))
                .or_else(|| object.get("op"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                Some(name) => name,
                None => {
                    return Err(format!(
                        "fallback JSON operation {} is missing a name",
                        index + 1
                    ));
                }
            };
            if !SOUL_OPERATION_NAMES.contains(&name) {
                return Ok(None);
            }
            let arguments = match object.get("arguments") {
                Some(Value::Object(arguments)) => Value::Object(arguments.clone()),
                Some(arguments) => arguments.clone(),
                None => Value::Object(
                    object
                        .iter()
                        .filter(|(key, _)| !matches!(key.as_str(), "name" | "tool" | "op"))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
            };
            Ok(Some(ProposedToolCall {
                provider_call_id: Some(format!("json_op_{}", index + 1)),
                name: name.to_owned(),
                arguments,
                raw_arguments: None,
                provider_replay: None,
            }))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|calls| calls.into_iter().flatten().collect())
}

fn parse_fallback_xml(raw: &str) -> Result<Vec<ProposedToolCall>, String> {
    let normalized = normalize_structured_fallback_text(raw);
    let mut reader = Reader::from_str(&normalized);
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut root_seen = false;
    let mut current_operation: Option<String> = None;
    let mut current_arguments = Map::new();
    let mut current_field: Option<String> = None;
    let mut calls = Vec::new();
    let mut operation_index = 0usize;
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if !root_seen && SOUL_OPERATION_ROOTS.contains(&tag.as_str()) {
                    root_seen = true;
                } else if root_seen
                    && current_operation.is_none()
                    && SOUL_OPERATION_NAMES.contains(&tag.as_str())
                {
                    current_operation = Some(tag);
                    current_arguments = Map::new();
                    ingest_xml_attributes(&mut current_arguments, &event);
                } else if current_operation.is_some() {
                    current_field = Some(tag);
                }
            }
            Ok(Event::Empty(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if !root_seen && SOUL_OPERATION_ROOTS.contains(&tag.as_str()) {
                    root_seen = true;
                } else if root_seen
                    && current_operation.is_none()
                    && SOUL_OPERATION_NAMES.contains(&tag.as_str())
                {
                    let mut arguments = Map::new();
                    ingest_xml_attributes(&mut arguments, &event);
                    operation_index += 1;
                    calls.push(fallback_call(
                        format!("xml_op_{operation_index}"),
                        tag,
                        arguments,
                    ));
                }
            }
            Ok(Event::Text(event)) => {
                if let (Some(field), Some(_)) =
                    (current_field.as_deref(), current_operation.as_ref())
                {
                    let text = String::from_utf8_lossy(event.as_ref());
                    let text = unescape(&text)
                        .map_err(|error| format!("fallback XML text decode error: {error}"))?;
                    append_text_field(&mut current_arguments, field, &text);
                }
            }
            Ok(Event::CData(event)) => {
                if let (Some(field), Some(_)) =
                    (current_field.as_deref(), current_operation.as_ref())
                {
                    append_text_field(
                        &mut current_arguments,
                        field,
                        &String::from_utf8_lossy(event.as_ref()),
                    );
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if let (Some(field), Some(_)) =
                    (current_field.as_deref(), current_operation.as_ref())
                {
                    let text = decode_xml_reference(event)?;
                    append_text_field(&mut current_arguments, field, &text);
                }
            }
            Ok(Event::End(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if current_field.as_deref() == Some(tag.as_str()) {
                    current_field = None;
                } else if current_operation.as_deref() == Some(tag.as_str()) {
                    coerce_numeric_strings(&mut current_arguments);
                    operation_index += 1;
                    calls.push(fallback_call(
                        format!("xml_op_{operation_index}"),
                        current_operation.take().unwrap_or_default(),
                        std::mem::take(&mut current_arguments),
                    ));
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(format!("fallback XML parse error: {error}")),
            _ => {}
        }
        buffer.clear();
    }
    if !root_seen {
        return Err("fallback response did not contain a soul_ops root".to_owned());
    }
    Ok(calls)
}

fn ingest_xml_attributes(
    arguments: &mut Map<String, Value>,
    event: &quick_xml::events::BytesStart<'_>,
) {
    for attribute in event.attributes().flatten() {
        let key = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
        let Ok(raw) = attribute.unescape_value() else {
            continue;
        };
        if let Ok(number) = raw.trim().parse::<f64>()
            && let Some(number) = serde_json::Number::from_f64(number)
        {
            arguments.insert(key, Value::Number(number));
            continue;
        }
        arguments.insert(key, Value::String(raw.into_owned()));
    }
}

fn decode_xml_reference(reference: BytesRef<'_>) -> Result<String, String> {
    if let Ok(Some(character)) = reference.resolve_char_ref() {
        return Ok(character.to_string());
    }
    let content = reference
        .xml_content()
        .map_err(|error| format!("fallback XML reference decode error: {error}"))?;
    Ok(resolve_xml_entity(&content)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("&{content};")))
}

fn append_text_field(arguments: &mut Map<String, Value>, key: &str, fragment: &str) {
    if fragment.is_empty() {
        return;
    }
    match arguments.get_mut(key) {
        Some(Value::String(existing)) => existing.push_str(fragment),
        _ => {
            arguments.insert(key.to_owned(), Value::String(fragment.to_owned()));
        }
    }
}

fn coerce_numeric_strings(arguments: &mut Map<String, Value>) {
    let numeric_fields = RELATIONSHIP_DEFAULTS_FIELDS
        .iter()
        .copied()
        .collect::<HashSet<_>>();
    for (key, value) in arguments.iter_mut() {
        if !numeric_fields.contains(key.as_str()) {
            if let Value::String(text) = value {
                *text = text.trim().to_owned();
            }
            continue;
        }
        if let Value::String(text) = value
            && let Ok(number) = text.trim().parse::<f64>()
            && let Some(number) = serde_json::Number::from_f64(number)
        {
            *value = Value::Number(number);
        }
    }
    arguments.retain(|_, value| !matches!(value, Value::String(text) if text.is_empty()));
}

fn fallback_call(
    provider_call_id: String,
    name: String,
    arguments: Map<String, Value>,
) -> ProposedToolCall {
    ProposedToolCall {
        provider_call_id: Some(provider_call_id),
        name,
        arguments: Value::Object(arguments),
        raw_arguments: None,
        provider_replay: None,
    }
}

#[must_use]
pub fn soul_writer_tool_request(text: &dyn Fn(&str) -> String) -> ToolRequest {
    let identity_properties = json!({
        "essence": { "type": "string" },
        "traits": { "type": "string" },
        "backstory": { "type": "string" },
        "appearance": { "type": "string" },
        "goals": { "type": "string" },
        "likes": { "type": "string" },
        "voice": { "type": "string" },
        "relationalStyle": { "type": "string" },
        "vulnerabilities": { "type": "string" },
        "fears": { "type": "string" },
        "habits": { "type": "string" },
        "boundaries": { "type": "string" }
    });
    ToolRequest {
        definitions: vec![
            ToolDefinition {
                name: SET_IDENTITY_TOOL_NAME.to_owned(),
                description: Some(text(SOUL_WRITER_TOOL_TEXT_KEYS[0])),
                parameters: json!({
                    "type": "object",
                    "properties": identity_properties
                }),
                version: 1,
            },
            ToolDefinition {
                name: SET_AUTHORED_FACTS_TOOL_NAME.to_owned(),
                description: Some(text(SOUL_WRITER_TOOL_TEXT_KEYS[1])),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "facts": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "category": { "type": "string", "enum": TEXT_FIELDS },
                                    "value": { "type": "string" },
                                    "policy": { "type": "string", "enum": ["historical", "current", "adaptive"] },
                                    "slot": { "type": "string" },
                                    "confidence": { "type": "number", "minimum": 0, "maximum": 1 },
                                    "weight": { "type": "number", "minimum": 0, "maximum": 1 },
                                    "locked": { "type": "boolean" }
                                },
                                "required": ["category", "value", "policy", "slot", "confidence", "weight", "locked"]
                            }
                        }
                    },
                    "required": ["facts"]
                }),
                version: 1,
            },
            ToolDefinition {
                name: SET_REGULATION_STYLE_TOOL_NAME.to_owned(),
                description: Some(text(SOUL_WRITER_TOOL_TEXT_KEYS[2])),
                parameters: choice_parameters(REGULATION_STYLE_CHOICES),
                version: 1,
            },
            ToolDefinition {
                name: SET_RELATIONSHIP_DEFAULTS_TOOL_NAME.to_owned(),
                description: Some(text(SOUL_WRITER_TOOL_TEXT_KEYS[3])),
                parameters: numeric_parameters(RELATIONSHIP_DEFAULTS_FIELDS),
                version: 1,
            },
            ToolDefinition {
                name: SOUL_WRITER_DONE_TOOL_NAME.to_owned(),
                description: Some(text(SOUL_WRITER_TOOL_TEXT_KEYS[4])),
                parameters: json!({
                    "type": "object",
                    "properties": { "notes": { "type": "string" } }
                }),
                version: 1,
            },
        ],
        choice: ToolChoice::Required,
    }
}

fn choice_parameters(choices: &[(&str, &[&str], &str)]) -> Value {
    let properties = choices
        .iter()
        .map(|(field, options, _)| {
            (
                (*field).to_owned(),
                json!({ "type": "string", "enum": options }),
            )
        })
        .collect::<Map<_, _>>();
    json!({ "type": "object", "properties": properties })
}

fn numeric_parameters(fields: &[&str]) -> Value {
    let properties = fields
        .iter()
        .map(|field| {
            (
                (*field).to_owned(),
                json!({ "type": "number", "minimum": 0, "maximum": 1 }),
            )
        })
        .collect::<Map<_, _>>();
    json!({ "type": "object", "properties": properties })
}

#[must_use]
pub fn normalize_soul_writer_draft(current: Option<&Value>) -> Value {
    let mut working = default_soul_value();
    let Some(current) = current.and_then(Value::as_object) else {
        return working;
    };

    if let Some(soul_in) = current.get("soul").and_then(Value::as_object)
        && let Some(soul_out) = working.get_mut("soul").and_then(Value::as_object_mut)
    {
        for key in TEXT_FIELDS {
            if let Some(Value::String(value)) = soul_in.get(*key) {
                soul_out.insert((*key).to_owned(), Value::String(value.clone()));
            }
        }
        if let Some(style_in) = soul_in.get("regulationStyle")
            && let Some(style_out) = soul_out.get_mut("regulationStyle")
        {
            apply_choices(style_out, style_in);
        }
    }
    if let Some(relationship_in) = current
        .get("relationshipDefaults")
        .and_then(Value::as_object)
        && let Some(relationship_out) = working
            .get_mut("relationshipDefaults")
            .and_then(Value::as_object_mut)
    {
        copy_numeric_values(
            relationship_in,
            relationship_out,
            RELATIONSHIP_DEFAULTS_FIELDS,
            RELATIONSHIP_BIPOLAR_FIELDS,
        );
    }
    if let Some(facts) = current.get("authoredFacts").and_then(Value::as_array)
        && let Some(root) = working.as_object_mut()
    {
        root.insert("authoredFacts".to_owned(), Value::Array(facts.clone()));
    }
    working
}

#[must_use]
pub fn reduce_soul_writer_calls(
    current: Option<&Value>,
    calls: &[ProposedToolCall],
    now: TimestampMillis,
) -> SoulWriterReduction {
    let mut draft = normalize_soul_writer_draft(current);
    let mut results = Vec::new();
    let mut completed = false;
    for call in calls {
        let (done, result) = apply_call(&mut draft, call, now);
        results.push(result);
        if done {
            completed = true;
            break;
        }
    }
    SoulWriterReduction {
        draft,
        results,
        completed,
    }
}

fn default_soul_value() -> Value {
    let text = TEXT_FIELDS
        .iter()
        .map(|field| ((*field).to_owned(), Value::String(String::new())))
        .collect::<Map<_, _>>();
    let regulation = REGULATION_STYLE_CHOICES
        .iter()
        .map(|(field, _, start)| ((*field).to_owned(), json!(start)))
        .collect::<Map<_, _>>();
    let relationship = zero_numeric_values(RELATIONSHIP_DEFAULTS_FIELDS);
    let mut soul = text;
    soul.insert("regulationStyle".to_owned(), Value::Object(regulation));
    json!({
        "soul": soul,
        "authoredFacts": [],
        "relationshipDefaults": relationship
    })
}

fn zero_numeric_values(fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .map(|field| ((*field).to_owned(), json!(0.0)))
        .collect()
}

fn copy_numeric_values(
    source: &Map<String, Value>,
    target: &mut Map<String, Value>,
    fields: &[&str],
    signed_fields: &[&str],
) {
    for key in fields {
        if let Some(value) = source.get(*key).and_then(Value::as_f64) {
            insert_clamped(target, key, value, signed_fields.contains(key));
        }
    }
}

fn insert_clamped(target: &mut Map<String, Value>, key: &str, value: f64, signed: bool) {
    let value = if signed {
        value.clamp(-1.0, 1.0)
    } else {
        value.clamp(0.0, 1.0)
    };
    if let Some(value) = serde_json::Number::from_f64(value) {
        target.insert(key.to_owned(), Value::Number(value));
    }
}

fn apply_call(draft: &mut Value, call: &ProposedToolCall, now: TimestampMillis) -> (bool, Value) {
    match call.name.as_str() {
        SET_IDENTITY_TOOL_NAME => {
            let applied = apply_identity(draft, &call.arguments);
            (false, json!({ "ok": true, "applied": applied }))
        }
        SET_AUTHORED_FACTS_TOOL_NAME => {
            let applied = apply_authored_facts(draft, &call.arguments, now);
            (false, json!({ "ok": true, "applied": applied }))
        }
        SET_REGULATION_STYLE_TOOL_NAME => {
            let applied = draft
                .pointer_mut("/soul/regulationStyle")
                .map(|style| apply_choices(style, &call.arguments))
                .unwrap_or_default();
            (false, json!({ "ok": true, "applied": applied }))
        }
        SET_RELATIONSHIP_DEFAULTS_TOOL_NAME => {
            let applied = apply_numeric_section(
                draft,
                &["relationshipDefaults"],
                RELATIONSHIP_DEFAULTS_FIELDS,
                RELATIONSHIP_BIPOLAR_FIELDS,
                &call.arguments,
            );
            (false, json!({ "ok": true, "applied": applied }))
        }
        SOUL_WRITER_DONE_TOOL_NAME => (true, json!({ "ok": true, "done": true })),
        _ => (
            false,
            json!({ "ok": false, "error": "unknown_tool", "name": call.name }),
        ),
    }
}

fn apply_identity(draft: &mut Value, arguments: &Value) -> Vec<String> {
    let mut applied = Vec::new();
    let Some(arguments) = arguments.as_object() else {
        return applied;
    };
    let Some(soul) = draft.get_mut("soul").and_then(Value::as_object_mut) else {
        return applied;
    };
    for key in TEXT_FIELDS {
        if let Some(text) = arguments.get(*key).and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() {
                soul.insert((*key).to_owned(), Value::String(text.to_owned()));
                applied.push((*key).to_owned());
            }
        }
    }
    applied
}

fn apply_authored_facts(draft: &mut Value, arguments: &Value, now: TimestampMillis) -> usize {
    let Some(raw_facts) = arguments.get("facts") else {
        return 0;
    };
    let parsed;
    let facts = match raw_facts {
        Value::Array(facts) => facts,
        Value::String(value) => {
            parsed = serde_json::from_str::<Vec<Value>>(value).unwrap_or_default();
            &parsed
        }
        _ => return 0,
    };
    let facts = facts
        .iter()
        .filter_map(|fact| parse_authored_fact(fact, now))
        .filter_map(|fact| serde_json::to_value(fact).ok())
        .collect::<Vec<_>>();
    let count = facts.len();
    if let Some(root) = draft.as_object_mut() {
        root.insert("authoredFacts".to_owned(), Value::Array(facts));
    }
    count
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthoredFact {
    id: String,
    category: String,
    value: String,
    kind: String,
    policy: String,
    slot: String,
    confidence: f64,
    evidence_count: u32,
    weight: f64,
    valid_from: TimestampMillis,
    locked: bool,
    source_memory_ids: Vec<String>,
    created_at: TimestampMillis,
}

fn parse_authored_fact(fact: &Value, now: TimestampMillis) -> Option<AuthoredFact> {
    let category = fact.get("category")?.as_str()?.trim();
    if !TEXT_FIELDS.contains(&category) {
        return None;
    }
    let value = fact.get("value")?.as_str()?.trim();
    let policy = fact.get("policy")?.as_str()?.trim();
    let slot = fact.get("slot")?.as_str()?.trim();
    if value.is_empty()
        || slot.is_empty()
        || !matches!(policy, "historical" | "current" | "adaptive")
    {
        return None;
    }
    let confidence = fact
        .get("confidence")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    if confidence < 0.7 {
        return None;
    }
    Some(AuthoredFact {
        id: uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("soul-fact\0{category}\0{slot}\0{value}\0{}", now.get()).as_bytes(),
        )
        .to_string(),
        category: category.to_owned(),
        value: value.to_owned(),
        kind: "authored".to_owned(),
        policy: policy.to_owned(),
        slot: slot.to_owned(),
        confidence,
        evidence_count: 1,
        weight: fact
            .get("weight")
            .and_then(Value::as_f64)
            .unwrap_or(1.0)
            .clamp(0.0, 1.0),
        valid_from: now,
        locked: policy == "historical"
            || fact.get("locked").and_then(Value::as_bool).unwrap_or(false),
        source_memory_ids: Vec::new(),
        created_at: now,
    })
}

/// Takes over every setting whose value is one of its choices.
fn apply_choices(style: &mut Value, arguments: &Value) -> Vec<String> {
    let mut applied = Vec::new();
    let (Some(target), Some(arguments)) = (style.as_object_mut(), arguments.as_object()) else {
        return applied;
    };
    for (field, options, _) in REGULATION_STYLE_CHOICES {
        if let Some(choice) = arguments.get(*field).and_then(Value::as_str)
            && let Some(option) = options
                .iter()
                .find(|option| option.eq_ignore_ascii_case(choice.trim()))
        {
            target.insert((*field).to_owned(), json!(option));
            applied.push((*field).to_owned());
        }
    }
    applied
}

fn apply_numeric_section(
    draft: &mut Value,
    path: &[&str],
    fields: &[&str],
    signed_fields: &[&str],
    arguments: &Value,
) -> Vec<String> {
    let mut applied = Vec::new();
    let Some(arguments) = arguments.as_object() else {
        return applied;
    };
    let mut node = draft;
    for segment in path {
        let Some(map) = node.as_object_mut() else {
            return applied;
        };
        let Some(next) = map.get_mut(*segment) else {
            return applied;
        };
        node = next;
    }
    let Some(target) = node.as_object_mut() else {
        return applied;
    };
    for key in fields {
        if let Some(value) = arguments.get(*key).and_then(Value::as_f64) {
            insert_clamped(target, key, value, signed_fields.contains(key));
            applied.push((*key).to_owned());
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authored_fact_ids_are_stable_across_reductions() {
        let calls = vec![call(
            SET_AUTHORED_FACTS_TOOL_NAME,
            json!({"facts": [{
                "category": "backstory",
                "value": "Raised by the sea",
                "policy": "historical",
                "slot": "origin",
                "confidence": 1.0
            }]}),
        )];
        let now = TimestampMillis::new(10);
        let first = reduce_soul_writer_calls(None, &calls, now);
        let second = reduce_soul_writer_calls(None, &calls, now);
        assert_eq!(first.draft, second.draft);
        assert_eq!(
            first.draft["authoredFacts"].as_array().map(Vec::len),
            Some(1)
        );
    }

    fn call(name: &str, arguments: Value) -> ProposedToolCall {
        ProposedToolCall {
            provider_call_id: None,
            name: name.to_owned(),
            arguments,
            raw_arguments: None,
            provider_replay: None,
        }
    }

    fn round(
        ordinal: u32,
        target: SoulWriterProfileTarget,
        calls: Vec<ProposedToolCall>,
        resulting_draft: Value,
    ) -> CompanionSoulWriterRoundCheckpoint {
        CompanionSoulWriterRoundCheckpoint {
            usage: None,
            fallback_usage: None,
            ordinal,
            profile_target: target,
            completed: calls
                .iter()
                .any(|call| call.name == SOUL_WRITER_DONE_TOOL_NAME),
            calls,
            resulting_draft,
            reduced_at: TimestampMillis::new(5),
        }
    }

    #[test]
    fn a_run_of_an_older_version_is_carried_over_and_a_current_one_is_left_alone() {
        let older_style = json!({
            "suppression": 0.4, "volatility": 0.0, "recoverySpeed": 0.0, "conflictAvoidance": 0.5,
            "reassuranceSeeking": 0.0, "protestBehavior": 0.0, "emotionalTransparency": 0.9,
            "attachmentActivation": 0.0, "pride": 0.0
        });
        let mut starting = json!({
            "soul": { "essence": "Quiet", "baselineAffect": { "warmth": 0.6 }, "regulationStyle": older_style },
            "relationshipDefaults": { "closeness": 0.2, "trust": 0.0, "affection": 0.0, "tension": 0.0 },
            "authoredFacts": []
        });
        let older_result = starting.clone();
        let mut rounds = vec![
            round(
                0,
                SoulWriterProfileTarget::Primary,
                vec![
                    call("set_baseline_affect", json!({ "warmth": 0.9 })),
                    call(
                        "set_regulation_style",
                        json!({ "recoverySpeed": 0.8, "volatility": "0.7" }),
                    ),
                ],
                older_result.clone(),
            ),
            round(
                1,
                SoulWriterProfileTarget::Fallback,
                vec![
                    call("set_identity", json!({ "traits": "Careful" })),
                    call("done", json!({})),
                ],
                older_result,
            ),
        ];
        carry_over_older_soul_writer_run(&mut starting, &mut rounds);

        assert_eq!(starting, normalize_soul_writer_draft(Some(&starting)));
        assert_eq!(starting["soul"]["essence"], "Quiet");
        assert_eq!(starting["relationshipDefaults"]["closeness"], 0.2);
        assert_eq!(
            starting["soul"]["regulationStyle"],
            json!({ "emotionRegulation": "slow", "emotionality": "even", "conflictBehavior": "standard", "openness": "vocal" })
        );
        assert_eq!(
            rounds[0].resulting_draft["soul"]["regulationStyle"],
            json!({ "emotionRegulation": "fast", "emotionality": "spirited", "conflictBehavior": "standard", "openness": "vocal" })
        );
        // The fallback starts over from the starting draft, as it did when the run was written.
        assert_eq!(
            rounds[1].resulting_draft["soul"]["regulationStyle"]["emotionRegulation"],
            "slow"
        );
        assert_eq!(rounds[1].resulting_draft["soul"]["traits"], "Careful");
        assert!(rounds[1].completed);

        let carried = (starting.clone(), rounds.clone());
        carry_over_older_soul_writer_run(&mut starting, &mut rounds);
        assert_eq!((starting, rounds), carried);

        // A current run keeps even a draft that does not follow from its calls: that is for validation to say.
        let mut current = normalize_soul_writer_draft(None);
        let mut current_rounds = vec![round(
            0,
            SoulWriterProfileTarget::Primary,
            vec![call("set_regulation_style", json!({ "volatility": 0.9 }))],
            json!({ "soul": {} }),
        )];
        let untouched = (current.clone(), current_rounds.clone());
        carry_over_older_soul_writer_run(&mut current, &mut current_rounds);
        assert_eq!((current, current_rounds), untouched);
    }

    #[test]
    fn required_tool_contract_matches_legacy() {
        let request = soul_writer_tool_request(&|key| key.to_owned());
        assert_eq!(request.choice, ToolChoice::Required);
        assert_eq!(
            request
                .definitions
                .iter()
                .map(|definition| definition.name.as_str())
                .collect::<Vec<_>>(),
            [
                "set_identity",
                "set_authored_facts",
                "set_regulation_style",
                "set_relationship_defaults",
                "done"
            ]
        );
        request.validate().expect("valid tool request");
    }

    #[test]
    fn partial_current_value_is_completed_and_clamped_like_legacy() {
        let existing_fact = json!({ "id": "keep-verbatim" });
        let current = json!({
            "soul": {
                "essence": "Quiet",
                "baselineAffect": { "warmth": 2.0 },
                "regulationStyle": { "pride": -0.5, "openness": "vocal", "emotionality": "wild" }
            },
            "relationshipDefaults": { "closeness": -2.0, "tension": 2.0 },
            "authoredFacts": [existing_fact.clone()]
        });
        let draft = normalize_soul_writer_draft(Some(&current));
        assert_eq!(draft["soul"]["essence"], "Quiet");
        assert_eq!(draft["soul"]["traits"], "");
        // What an older draft carried of baseline emotions and sliders is not taken over.
        assert_eq!(draft["soul"].get("baselineAffect"), None);
        assert_eq!(
            draft["soul"]["regulationStyle"],
            json!({
                "emotionRegulation": "medium",
                "emotionality": "standard",
                "conflictBehavior": "standard",
                "openness": "vocal"
            })
        );
        assert_eq!(draft["relationshipDefaults"]["closeness"], -1.0);
        assert_eq!(draft["relationshipDefaults"]["tension"], 1.0);
        assert_eq!(draft["authoredFacts"], json!([existing_fact]));
    }

    #[test]
    fn calls_apply_in_order_and_done_stops_later_calls() {
        let reduction = reduce_soul_writer_calls(
            None,
            &[
                call("set_identity", json!({ "traits": " First " })),
                call("set_identity", json!({ "traits": "Second" })),
                call("done", json!({})),
                call("set_identity", json!({ "traits": "Ignored" })),
            ],
            TimestampMillis::new(7),
        );
        assert!(reduction.completed);
        assert_eq!(reduction.results.len(), 3);
        assert_eq!(reduction.draft["soul"]["traits"], "Second");
        assert_eq!(reduction.results[2], json!({ "ok": true, "done": true }));
    }

    #[test]
    fn regulation_takes_its_choices_and_numeric_sections_keep_their_bounds() {
        let reduction = reduce_soul_writer_calls(
            None,
            &[
                call("set_baseline_affect", json!({ "warmth": 2.0 })),
                call(
                    "set_regulation_style",
                    json!({ "emotionRegulation": " Slow ", "conflictBehavior": "stand_ground", "openness": "loud", "pride": 0.5 }),
                ),
                call(
                    "set_relationship_defaults",
                    json!({ "closeness": -2.0, "trust": 2.0, "tension": -1.0 }),
                ),
            ],
            TimestampMillis::new(7),
        );
        assert_eq!(reduction.results[0]["error"], "unknown_tool");
        assert_eq!(
            reduction.results[1]["applied"],
            json!(["emotionRegulation", "conflictBehavior"])
        );
        assert_eq!(
            reduction.draft["soul"]["regulationStyle"],
            json!({
                "emotionRegulation": "slow",
                "emotionality": "standard",
                "conflictBehavior": "stand_ground",
                "openness": "standard"
            })
        );
        let config: crate::CompanionSoulConfig =
            serde_json::from_value(reduction.draft.clone()).expect("the draft is a soul config");
        assert_eq!(
            config.soul.regulation_style.emotion_regulation,
            crate::EmotionRegulation::Slow
        );
        assert_eq!(reduction.draft["relationshipDefaults"]["closeness"], -1.0);
        assert_eq!(reduction.draft["relationshipDefaults"]["trust"], 1.0);
        assert_eq!(reduction.draft["relationshipDefaults"]["tension"], 0.0);
    }

    #[test]
    fn authored_facts_preserve_legacy_defaults_and_historical_locking() {
        let reduction = reduce_soul_writer_calls(
            None,
            &[call(
                "set_authored_facts",
                json!({
                    "facts": [
                        {
                            "category": "backstory",
                            "value": " Survived the winter evacuation ",
                            "policy": "historical",
                            "slot": " winter-evacuation ",
                            "confidence": 0.98,
                            "weight": 2.0,
                            "locked": false
                        },
                        {
                            "category": "fears",
                            "value": "Probably fears snow",
                            "policy": "adaptive",
                            "slot": "snow",
                            "confidence": 0.4,
                            "weight": 0.5,
                            "locked": false
                        }
                    ]
                }),
            )],
            TimestampMillis::new(7),
        );
        let facts = reduction.draft["authoredFacts"].as_array().expect("facts");
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0]["category"], "backstory");
        assert_eq!(facts[0]["value"], "Survived the winter evacuation");
        assert_eq!(facts[0]["kind"], "authored");
        assert_eq!(facts[0]["locked"], true);
        assert_eq!(facts[0]["weight"], 1.0);
        assert_eq!(facts[0]["evidenceCount"], 1);
        assert_eq!(facts[0]["validFrom"], 7);
        assert_eq!(reduction.results[0], json!({ "ok": true, "applied": 1 }));
    }

    fn text() -> SoulWriterPromptText {
        SoulWriterPromptText {
            not_provided: "Not provided.".into(),
            no_direction: "No special direction.".into(),
            final_instruction: "Author".into(),
        }
    }

    #[test]
    fn prompt_values_copy_legacy_missing_value_and_json_rules() {
        let current = json!({ "soul": { "traits": "Careful" } });
        let values = soul_writer_prompt_values(
            "  Mira  ",
            Some("  Canon  "),
            Some(" "),
            None,
            Some(&current),
            Some("  Be reserved  "),
            &text(),
        );
        assert_eq!(values.character_name, "Mira");
        assert_eq!(values.character_definition, "Canon");
        assert_eq!(values.character_description, "Not provided.");
        assert_eq!(values.opening_context, "Not provided.");
        assert_eq!(
            values.current_soul,
            serde_json::to_string_pretty(&current).expect("json")
        );
        assert_eq!(values.user_notes, "Be reserved");
        assert_eq!(values.final_instruction, "Author");

        let empty = soul_writer_prompt_values("Mira", None, None, None, None, None, &text());
        assert_eq!(empty.current_soul, "{}");
        assert_eq!(empty.user_notes, "No special direction.");
    }

    #[test]
    fn json_fallback_preserves_aliases_inline_arguments_and_order() {
        let calls = parse_soul_writer_fallback_calls(
            r#"```json
            {"ops":[
                {"tool":"ignored","value":1},
                {"op":"set_identity","traits":"Careful"},
                {"name":"set_regulation_style","arguments":{"openness":"vocal"}},
                {"name":"done","arguments":{}}
            ]}
            ```"#,
            SoulWriterFallbackFormat::Json,
        )
        .expect("json fallback");
        assert_eq!(
            calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            ["set_identity", "set_regulation_style", "done"]
        );
        assert_eq!(calls[0].provider_call_id.as_deref(), Some("json_op_2"));
        assert_eq!(calls[0].arguments, json!({ "traits": "Careful" }));
        assert_eq!(calls[1].arguments, json!({ "openness": "vocal" }));
    }

    #[test]
    fn xml_fallback_copies_numeric_text_entity_and_authored_fact_handling() {
        let calls = parse_soul_writer_fallback_calls(
            r#"<soul_ops>
                <set_identity><traits> Calm &amp; careful </traits></set_identity>
                <set_authored_facts><facts>[{"category":"backstory","value":"Moved to the coast","policy":"historical","slot":"coast-move","confidence":1,"weight":1,"locked":true}]</facts></set_authored_facts>
                <set_relationship_defaults closeness="-0.5" tension="1.5" />
                <done />
            </soul_ops>"#,
            SoulWriterFallbackFormat::Xml,
        )
        .expect("xml fallback");
        assert_eq!(
            calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            [
                "set_identity",
                "set_authored_facts",
                "set_relationship_defaults",
                "done"
            ]
        );
        assert_eq!(calls[0].arguments["traits"], "Calm & careful");
        assert!(
            calls[1].arguments["facts"]
                .as_str()
                .is_some_and(|facts| facts.contains("coast-move"))
        );
        assert_eq!(calls[2].arguments["closeness"], -0.5);
        assert_eq!(calls[2].arguments["tension"], 1.5);

        let reduction = reduce_soul_writer_calls(None, &calls, TimestampMillis::new(9));
        assert!(reduction.completed);
        assert_eq!(reduction.draft["soul"]["traits"], "Calm & careful");
        assert_eq!(reduction.draft["authoredFacts"][0]["locked"], true);
        assert_eq!(reduction.draft["relationshipDefaults"]["closeness"], -0.5);
        assert_eq!(reduction.draft["relationshipDefaults"]["tension"], 1.0);
    }

    #[test]
    fn malformed_fallbacks_are_rejected() {
        assert!(
            parse_soul_writer_fallback_calls(
                r#"{"operations":[{"value":1}]}"#,
                SoulWriterFallbackFormat::Json,
            )
            .is_err()
        );
        assert!(
            parse_soul_writer_fallback_calls(
                "<set_identity><traits>orphan</traits></set_identity>",
                SoulWriterFallbackFormat::Xml,
            )
            .is_err()
        );
    }
}
