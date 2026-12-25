use lettuce_conversations::ProposedToolCall;
use quick_xml::{
    Reader,
    escape::{resolve_xml_entity, unescape},
    events::{BytesRef, BytesStart, Event},
};
use serde_json::{Map, Value};

use crate::DynamicMemoryStructuredFallbackFormat;

const ROOT_TAGS: &[&str] = &["memory_ops", "operations"];
const OPERATION_TAGS: &[&str] = &[
    "create_memory",
    "delete_memory",
    "pin_memory",
    "unpin_memory",
    "done",
];

/// Runtime catalog key of the structured-output fallback instruction.
#[must_use]
pub const fn memory_operations_fallback_prompt_key(
    format: DynamicMemoryStructuredFallbackFormat,
) -> &'static str {
    match format {
        DynamicMemoryStructuredFallbackFormat::Json => "memory_fallback_json",
        DynamicMemoryStructuredFallbackFormat::Xml => "memory_fallback_xml",
    }
}

pub fn parse_memory_operations_from_text(
    raw: &str,
    format: DynamicMemoryStructuredFallbackFormat,
) -> Result<Vec<ProposedToolCall>, StructuredFallbackError> {
    match format {
        DynamicMemoryStructuredFallbackFormat::Json => parse_json(raw),
        DynamicMemoryStructuredFallbackFormat::Xml => parse_xml(raw),
    }
}

fn normalize(raw: &str) -> String {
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

/// Model-written XML made readable: reasoning blocks go, field contents become CDATA, the rest is escaped.
fn lenient_xml(raw: &str) -> String {
    let source = crate::text::strip_thinking_tags(&normalize(raw));
    escape_bare(&wrap_fields(&source))
}

const FIELD_TAGS: &[&str] = &[
    "text",
    "category",
    "id",
    "summary",
    "important",
    "confidence",
];

/// Puts the content of every argument field into CDATA, so markup-like text inside it stays text.
fn wrap_fields(source: &str) -> String {
    let mut out = String::with_capacity(source.len() + 64);
    let mut rest = source;
    loop {
        let next = FIELD_TAGS
            .iter()
            .filter_map(|tag| {
                let open = format!("<{tag}>");
                rest.find(&open).map(|at| (at, open, format!("</{tag}>")))
            })
            .min_by_key(|(at, ..)| *at);
        let Some((at, open, close)) = next else { break };
        let body_start = at + open.len();
        let Some(length) = rest[body_start..].find(&close) else {
            break;
        };
        let body = &rest[body_start..body_start + length];
        out.push_str(&rest[..body_start]);
        if body.contains("<![CDATA[") {
            out.push_str(body);
        } else {
            let plain = unescape(&escape_bare(body))
                .map_or_else(|_| body.to_owned(), |text| text.into_owned());
            out.push_str("<![CDATA[");
            out.push_str(&plain.replace("]]>", "]]]]><![CDATA[>"));
            out.push_str("]]>");
        }
        out.push_str(&close);
        rest = &rest[body_start + length + close.len()..];
    }
    out.push_str(rest);
    out
}

/// Drops control characters and escapes a bare `&` or `<` outside CDATA.
fn escape_bare(source: &str) -> String {
    let mut out = String::with_capacity(source.len() + 16);
    let mut rest = source;
    while let Some(character) = rest.chars().next() {
        let tail = &rest[character.len_utf8()..];
        if rest.starts_with("<![CDATA[") {
            let end = rest.find("]]>").map_or(rest.len(), |at| at + 3);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        match character {
            '&' if !starts_reference(tail) => out.push_str("&amp;"),
            '<' if !tail.starts_with(|next: char| {
                next.is_alphabetic() || matches!(next, '/' | '!' | '?' | '_')
            }) =>
            {
                out.push_str("&lt;");
            }
            '\t' | '\n' | '\r' => out.push(character),
            _ if character.is_control() => {}
            _ => out.push(character),
        }
        rest = tail;
    }
    out
}

/// Whether the text after an `&` completes an entity or character reference.
fn starts_reference(tail: &str) -> bool {
    let Some(body) = tail
        .char_indices()
        .take(33)
        .find_map(|(at, character)| (character == ';').then(|| &tail[..at]))
    else {
        return false;
    };
    match body.strip_prefix('#') {
        Some(number) => match number.strip_prefix(['x', 'X']) {
            Some(hex) => !hex.is_empty() && hex.chars().all(|digit| digit.is_ascii_hexdigit()),
            None => !number.is_empty() && number.chars().all(|digit| digit.is_ascii_digit()),
        },
        None => {
            body.starts_with(|first: char| first.is_alphabetic() || first == '_')
                && body
                    .chars()
                    .all(|part| part.is_alphanumeric() || matches!(part, '_' | '-' | '.'))
        }
    }
}

fn json_snippet(raw: &str) -> Option<&str> {
    let mut start = None;
    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    for (index, ch) in raw.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => {
                start.get_or_insert(index);
                stack.push(ch);
            }
            '}' if stack.pop() == Some('{') => {
                if stack.is_empty() {
                    return start.map(|begin| &raw[begin..=index]);
                }
            }
            ']' if stack.pop() == Some('[') => {
                if stack.is_empty() {
                    return start.map(|begin| &raw[begin..=index]);
                }
            }
            '}' | ']' => return None,
            _ => {}
        }
    }
    None
}

fn parse_json(raw: &str) -> Result<Vec<ProposedToolCall>, StructuredFallbackError> {
    let normalized = normalize(raw);
    let value: Value = serde_json::from_str(json_snippet(&normalized).unwrap_or(&normalized))
        .map_err(|error| {
            tracing::warn!(%error, "fallback operations response is not valid JSON");
            StructuredFallbackError::InvalidJson {
                reason: "response is not parseable JSON",
            }
        })?;
    let operations = match &value {
        Value::Array(items) => items,
        Value::Object(map) => map
            .get("operations")
            .or_else(|| map.get("toolCalls"))
            .or_else(|| map.get("calls"))
            .and_then(Value::as_array)
            .ok_or(StructuredFallbackError::InvalidJson {
                reason: "JSON object has no operations array",
            })?,
        _ => {
            return Err(StructuredFallbackError::InvalidJson {
                reason: "JSON value is neither an array nor an object",
            });
        }
    };
    operations
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let item = item
                .as_object()
                .ok_or(StructuredFallbackError::InvalidJson {
                    reason: "operation is not an object",
                })?;
            let name = item
                .get("name")
                .or_else(|| item.get("tool"))
                .or_else(|| item.get("op"))
                .or_else(|| item.get("action"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or(StructuredFallbackError::MissingOperationName)?;
            let arguments = match item.get("arguments") {
                Some(Value::String(raw)) => {
                    serde_json::from_str(raw).map_err(|_| StructuredFallbackError::InvalidJson {
                        reason: "operation arguments are not valid JSON",
                    })?
                }
                Some(value) => value.clone(),
                None => Value::Object(
                    item.iter()
                        .filter(|(key, _)| {
                            !matches!(key.as_str(), "name" | "tool" | "op" | "action")
                        })
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
            };
            let call = ProposedToolCall {
                provider_call_id: Some(format!("json_op_{}", index + 1)),
                name: name.to_owned(),
                arguments,
                raw_arguments: None,
                provider_replay: None,
            };
            call.validate()
                .map_err(|_| StructuredFallbackError::InvalidJson {
                    reason: "operation name or arguments are invalid",
                })?;
            Ok(call)
        })
        .collect()
}

fn attribute(element: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    element.attributes().flatten().find_map(|attribute| {
        (attribute.key.as_ref() == key)
            .then(|| {
                attribute
                    .unescape_value()
                    .ok()
                    .map(|value| value.into_owned())
            })
            .flatten()
    })
}

fn insert_string(arguments: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        arguments.insert(key.to_owned(), Value::String(value));
    }
}

fn insert_bool(arguments: &mut Map<String, Value>, key: &str, value: Option<String>) {
    let value = value.map(|value| value.trim().to_ascii_lowercase());
    if matches!(value.as_deref(), Some("true" | "1" | "yes")) {
        arguments.insert(key.to_owned(), Value::Bool(true));
    } else if matches!(value.as_deref(), Some("false" | "0" | "no")) {
        arguments.insert(key.to_owned(), Value::Bool(false));
    }
}

fn insert_number(arguments: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(number) = value
        .and_then(|value| value.trim().parse::<f64>().ok())
        .and_then(serde_json::Number::from_f64)
    {
        arguments.insert(key.to_owned(), Value::Number(number));
    }
}

fn operation_arguments(event: &BytesStart<'_>) -> Map<String, Value> {
    let mut arguments = Map::new();
    insert_string(&mut arguments, "text", attribute(event, b"text"));
    insert_string(&mut arguments, "category", attribute(event, b"category"));
    insert_string(&mut arguments, "id", attribute(event, b"id"));
    insert_string(&mut arguments, "summary", attribute(event, b"summary"));
    insert_bool(&mut arguments, "important", attribute(event, b"important"));
    insert_number(
        &mut arguments,
        "confidence",
        attribute(event, b"confidence"),
    );
    arguments
}

fn operation_name(event: &BytesStart<'_>) -> String {
    let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
    if tag == "operation" {
        attribute(event, b"name")
            .or_else(|| attribute(event, b"op"))
            .unwrap_or_default()
    } else {
        tag
    }
}

fn append(arguments: &mut Map<String, Value>, key: &str, fragment: &str) {
    if fragment.is_empty() {
        return;
    }
    match arguments.get_mut(key) {
        Some(Value::String(value)) => value.push_str(fragment),
        _ => {
            arguments.insert(key.to_owned(), Value::String(fragment.to_owned()));
        }
    }
}

fn decode_reference(reference: BytesRef<'_>) -> Result<String, StructuredFallbackError> {
    if let Ok(Some(character)) = reference.resolve_char_ref() {
        return Ok(character.to_string());
    }
    let content = reference.xml_content().map_err(|error| {
        tracing::warn!(%error, "fallback xml entity reference could not be read");
        StructuredFallbackError::InvalidXml {
            reason: "entity reference could not be read",
        }
    })?;
    Ok(resolve_xml_entity(&content).map_or_else(|| format!("&{content};"), str::to_owned))
}

fn push_xml_call(
    calls: &mut Vec<ProposedToolCall>,
    name: String,
    mut arguments: Map<String, Value>,
) {
    arguments.retain(|_, value| match value {
        Value::String(text) => {
            *text = text.trim().to_owned();
            !text.is_empty()
        }
        _ => true,
    });
    calls.push(ProposedToolCall {
        provider_call_id: Some(format!("xml_op_{}", calls.len() + 1)),
        name,
        arguments: Value::Object(arguments),
        raw_arguments: None,
        provider_replay: None,
    });
}

fn parse_xml(raw: &str) -> Result<Vec<ProposedToolCall>, StructuredFallbackError> {
    let normalized = lenient_xml(raw);
    let mut reader = Reader::from_str(&normalized);
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut root_seen = false;
    let mut root_closed = false;
    let mut open_tags = Vec::new();
    let mut current_name = None;
    let mut current_arguments = Map::new();
    let mut current_field = None;
    let mut calls = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if root_closed {
                    return Err(StructuredFallbackError::InvalidXml {
                        reason: "element follows the operations root",
                    });
                }
                open_tags.push(tag.clone());
                if !root_seen && ROOT_TAGS.contains(&tag.as_str()) {
                    root_seen = true;
                } else if root_seen && current_name.is_none() {
                    let name = operation_name(&event);
                    if OPERATION_TAGS.contains(&name.as_str()) {
                        current_arguments = operation_arguments(&event);
                        current_name = Some(name);
                    } else {
                        return Err(StructuredFallbackError::InvalidXml {
                            reason: "unrecognized operation",
                        });
                    }
                } else if current_name.is_some() {
                    current_field = Some(tag);
                }
            }
            Ok(Event::Empty(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if root_closed {
                    return Err(StructuredFallbackError::InvalidXml {
                        reason: "element follows the operations root",
                    });
                }
                if !root_seen && ROOT_TAGS.contains(&tag.as_str()) {
                    root_seen = true;
                    root_closed = true;
                } else if root_seen && current_name.is_none() {
                    let name = operation_name(&event);
                    if OPERATION_TAGS.contains(&name.as_str()) {
                        push_xml_call(&mut calls, name, operation_arguments(&event));
                    } else {
                        return Err(StructuredFallbackError::InvalidXml {
                            reason: "unrecognized operation",
                        });
                    }
                }
            }
            Ok(Event::Text(event)) => {
                if let Some(field) = current_field.as_deref() {
                    let encoded = String::from_utf8_lossy(event.as_ref());
                    let text = unescape(&encoded).map_err(|error| {
                        tracing::warn!(%error, "fallback xml text could not be unescaped");
                        StructuredFallbackError::InvalidXml {
                            reason: "text could not be unescaped",
                        }
                    })?;
                    append(&mut current_arguments, field, &text);
                } else if root_seen
                    && !root_closed
                    && !event.as_ref().iter().all(u8::is_ascii_whitespace)
                {
                    return Err(StructuredFallbackError::InvalidXml {
                        reason: "operations contain text outside an argument field",
                    });
                }
            }
            Ok(Event::CData(event)) => {
                if let Some(field) = current_field.as_deref() {
                    append(
                        &mut current_arguments,
                        field,
                        &String::from_utf8_lossy(event.as_ref()),
                    );
                } else if root_seen && !root_closed {
                    return Err(StructuredFallbackError::InvalidXml {
                        reason: "operations contain CDATA outside an argument field",
                    });
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if let Some(field) = current_field.as_deref() {
                    append(&mut current_arguments, field, &decode_reference(event)?);
                } else if root_seen && !root_closed {
                    return Err(StructuredFallbackError::InvalidXml {
                        reason: "operations contain a reference outside an argument field",
                    });
                }
            }
            Ok(Event::End(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                open_tags.pop();
                if current_field.as_deref() == Some(tag.as_str()) {
                    current_field = None;
                } else if current_name.as_deref() == Some(tag.as_str())
                    || (tag == "operation" && current_name.is_some())
                {
                    push_xml_call(
                        &mut calls,
                        current_name.take().unwrap_or_default(),
                        std::mem::take(&mut current_arguments),
                    );
                } else if ROOT_TAGS.contains(&tag.as_str()) {
                    root_closed = true;
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                tracing::warn!(%error, "fallback xml reader failed");
                return Err(StructuredFallbackError::InvalidXml {
                    reason: "xml reader failed",
                });
            }
            _ => {}
        }
        buffer.clear();
    }
    if !root_seen {
        return Err(StructuredFallbackError::InvalidXml {
            reason: "xml has no root element",
        });
    }
    if !root_closed || !open_tags.is_empty() || current_name.is_some() || current_field.is_some() {
        return Err(StructuredFallbackError::InvalidXml {
            reason: "xml operations are incomplete",
        });
    }
    Ok(calls)
}

const REPAIR_ROOT_TAGS: &[&str] = &["memory_repairs", "items"];

/// The categories a repair fallback response assigned, keyed by the exact
/// memory text it repaired.
pub fn parse_memory_repairs_from_text(
    raw: &str,
    format: DynamicMemoryStructuredFallbackFormat,
) -> Result<Vec<(String, crate::MemoryCategory)>, StructuredFallbackError> {
    match format {
        DynamicMemoryStructuredFallbackFormat::Json => parse_repairs_json(raw),
        DynamicMemoryStructuredFallbackFormat::Xml => parse_repairs_xml(raw),
    }
}

fn parse_repairs_json(
    raw: &str,
) -> Result<Vec<(String, crate::MemoryCategory)>, StructuredFallbackError> {
    let normalized = normalize(raw);
    let value: Value = serde_json::from_str(json_snippet(&normalized).unwrap_or(&normalized))
        .map_err(|error| {
            tracing::warn!(%error, "fallback repairs response is not valid JSON");
            StructuredFallbackError::InvalidJson {
                reason: "response is not parseable JSON",
            }
        })?;
    let items = match &value {
        Value::Array(items) => items,
        Value::Object(map) => map
            .get("items")
            .or_else(|| map.get("repairs"))
            .or_else(|| map.get("results"))
            .and_then(Value::as_array)
            .ok_or(StructuredFallbackError::InvalidJson {
                reason: "JSON object has no repairs array",
            })?,
        _ => {
            return Err(StructuredFallbackError::InvalidJson {
                reason: "JSON value is neither an array nor an object",
            });
        }
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            repair_entry(item.get("text")?.as_str()?, item.get("category")?.as_str()?)
        })
        .collect())
}

fn parse_repairs_xml(
    raw: &str,
) -> Result<Vec<(String, crate::MemoryCategory)>, StructuredFallbackError> {
    let normalized = lenient_xml(raw);
    let mut reader = Reader::from_str(&normalized);
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut root_seen = false;
    let mut current = None;
    let mut current_field = None;
    let mut repairs = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if !root_seen && REPAIR_ROOT_TAGS.contains(&tag.as_str()) {
                    root_seen = true;
                } else if root_seen && current.is_none() && tag == "item" {
                    current = Some(operation_arguments(&event));
                } else if current.is_some() {
                    current_field = Some(tag);
                }
            }
            Ok(Event::Empty(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if !root_seen && REPAIR_ROOT_TAGS.contains(&tag.as_str()) {
                    root_seen = true;
                } else if root_seen && tag == "item" {
                    push_repair(&mut repairs, operation_arguments(&event));
                }
            }
            Ok(Event::Text(event)) => {
                if let (Some(field), Some(arguments)) = (current_field.as_deref(), current.as_mut())
                {
                    let encoded = String::from_utf8_lossy(event.as_ref());
                    let text = unescape(&encoded).map_err(|error| {
                        tracing::warn!(%error, "fallback xml text could not be unescaped");
                        StructuredFallbackError::InvalidXml {
                            reason: "text could not be unescaped",
                        }
                    })?;
                    append(arguments, field, &text);
                }
            }
            Ok(Event::CData(event)) => {
                if let (Some(field), Some(arguments)) = (current_field.as_deref(), current.as_mut())
                {
                    append(arguments, field, &String::from_utf8_lossy(event.as_ref()));
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if let (Some(field), Some(arguments)) = (current_field.as_deref(), current.as_mut())
                {
                    append(arguments, field, &decode_reference(event)?);
                }
            }
            Ok(Event::End(event)) => {
                let tag = String::from_utf8_lossy(event.name().as_ref()).into_owned();
                if current_field.as_deref() == Some(tag.as_str()) {
                    current_field = None;
                } else if tag == "item"
                    && let Some(arguments) = current.take()
                {
                    push_repair(&mut repairs, arguments);
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                tracing::warn!(%error, "fallback xml reader failed");
                return Err(StructuredFallbackError::InvalidXml {
                    reason: "xml reader failed",
                });
            }
            _ => {}
        }
        buffer.clear();
    }
    if !root_seen {
        return Err(StructuredFallbackError::InvalidXml {
            reason: "xml has no root element",
        });
    }
    Ok(repairs)
}

fn push_repair(repairs: &mut Vec<(String, crate::MemoryCategory)>, arguments: Map<String, Value>) {
    let text = arguments.get("text").and_then(Value::as_str);
    let category = arguments.get("category").and_then(Value::as_str);
    if let (Some(text), Some(category)) = (text, category)
        && let Some(entry) = repair_entry(text, category)
    {
        repairs.push(entry);
    }
}

fn repair_entry(text: &str, category: &str) -> Option<(String, crate::MemoryCategory)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    crate::MemoryCategory::parse(category.trim()).map(|category| (text.to_owned(), category))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StructuredFallbackError {
    #[error("fallback response did not contain valid JSON operations: {reason}")]
    InvalidJson { reason: &'static str },
    #[error("fallback JSON operation is missing a name")]
    MissingOperationName,
    #[error("fallback response did not contain valid XML operations: {reason}")]
    InvalidXml { reason: &'static str },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn json_operations_require_object_entries_and_object_arguments() {
        for raw in [
            r#"{"operations":[null]}"#,
            r#"{"operations":[false,{"name":"done","arguments":{}}]}"#,
            r#"{"operations":[{"name":"done","arguments":[]}] }"#,
            r#"{"operations":[{"name":"done","arguments":"{"}]}"#,
        ] {
            assert!(
                parse_memory_operations_from_text(raw, DynamicMemoryStructuredFallbackFormat::Json)
                    .is_err(),
                "{raw}"
            );
        }
        let calls = parse_memory_operations_from_text(
            r#"{"operations":[{"name":"done","arguments":"{\"summary\":\"Complete\"}"}]}"#,
            DynamicMemoryStructuredFallbackFormat::Json,
        )
        .expect("JSON-encoded arguments");
        assert_eq!(calls[0].arguments, json!({"summary":"Complete"}));
        assert!(
            parse_memory_operations_from_text(
                r#"{"operations":[]}"#,
                DynamicMemoryStructuredFallbackFormat::Json,
            )
            .expect("valid empty JSON operations")
            .is_empty()
        );
    }

    #[test]
    fn xml_operations_must_close_and_cannot_hide_unknown_operations() {
        for raw in [
            "<memory_ops>",
            "<memory_ops><done />",
            "<memory_ops><create_memory><text>Partial</text>",
            "<memory_ops><unknown /></memory_ops>",
            "<memory_ops><unknown></unknown></memory_ops>",
            "<memory_ops /><done />",
            "<memory_ops>not an operation</memory_ops>",
            "<memory_ops><![CDATA[not an operation]]></memory_ops>",
            "<memory_ops>&amp;</memory_ops>",
        ] {
            assert!(
                parse_memory_operations_from_text(raw, DynamicMemoryStructuredFallbackFormat::Xml)
                    .is_err(),
                "{raw}"
            );
        }
        for raw in ["<memory_ops />", "<memory_ops></memory_ops>"] {
            assert!(
                parse_memory_operations_from_text(raw, DynamicMemoryStructuredFallbackFormat::Xml)
                    .expect("valid empty XML operations")
                    .is_empty()
            );
        }
    }

    #[test]
    fn parses_legacy_xml_wrapper_text_and_entities() {
        let calls = parse_memory_operations_from_text(
            "Here you go:\n```xml\n<memory_ops><create_memory important=\"true\"><text>Sam &amp; Elias reconciled</text><category>relationship</category></create_memory><done summary=\"all set\" /></memory_ops>\n```",
            DynamicMemoryStructuredFallbackFormat::Xml,
        )
        .expect("xml");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "create_memory");
        assert_eq!(
            calls[0].arguments,
            json!({"important":true,"text":"Sam & Elias reconciled","category":"relationship"})
        );
        assert_eq!(calls[1].arguments, json!({"summary":"all set"}));
    }

    #[test]
    fn xml_survives_bare_ampersands_angle_brackets_control_characters_and_reasoning() {
        let calls = parse_memory_operations_from_text(
            "<think>Trust & Savings, 3 < 5, <memory_ops> later</think>\n<memory_ops><create_memory important=\"true\"><text>Opened an account at Meridian Trust & Savings;\u{0} R&D budget < 5k &amp; rising \u{1b}&#233; <sigh> \"ok\" ]]> </b></text><category>other</category></create_memory><create_memory text=\"Tom & Ann\" category=\"relationship\" /><create_memory><text><![CDATA[A & B < C]]></text></create_memory><done /></memory_ops>",
            DynamicMemoryStructuredFallbackFormat::Xml,
        )
        .expect("lenient xml");
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[0].arguments["text"],
            json!(
                "Opened an account at Meridian Trust & Savings; R&D budget < 5k & rising é <sigh> \"ok\" ]]> </b>"
            )
        );
        assert_eq!(calls[1].arguments["text"], json!("Tom & Ann"));
        assert_eq!(calls[2].arguments["text"], json!("A & B < C"));

        let repairs = parse_memory_repairs_from_text(
            "<memory_repairs><item><text>Salt & pepper</text><category>preference</category></item></memory_repairs>",
            DynamicMemoryStructuredFallbackFormat::Xml,
        )
        .expect("lenient repairs");
        assert_eq!(repairs[0].0, "Salt & pepper");
    }

    #[test]
    fn xml_booleans_are_trimmed_and_case_insensitive_like_legacy() {
        let calls = parse_memory_operations_from_text(
            "<memory_ops><create_memory important=\" Yes \"><text>Mira likes tea</text><category>preference</category></create_memory><create_memory important=\"FALSE\"><text>Mira left the harbor</text><category>plot_event</category></create_memory><create_memory important=\"maybe\"><text>Mira hums</text><category>other</category></create_memory></memory_ops>",
            DynamicMemoryStructuredFallbackFormat::Xml,
        )
        .expect("xml");
        assert_eq!(calls[0].arguments["important"], json!(true));
        assert_eq!(calls[1].arguments["important"], json!(false));
        assert!(calls[2].arguments.get("important").is_none());
    }

    #[test]
    fn parses_legacy_json_wrapper_and_aliases() {
        let calls = parse_memory_operations_from_text(
            "Answer:\n```json\n{\"operations\":[{\"name\":\"create_memory\",\"arguments\":{\"text\":\"Sam apologized\",\"category\":\"plot_event\",\"important\":true}},{\"action\":\"done\",\"summary\":\"captured\"}]}\n```",
            DynamicMemoryStructuredFallbackFormat::Json,
        )
        .expect("json");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].provider_call_id.as_deref(), Some("json_op_1"));
        assert_eq!(calls[1].arguments, json!({"summary":"captured"}));
    }

    #[test]
    fn parses_legacy_repair_fallbacks_in_both_formats() {
        let xml = parse_memory_repairs_from_text(
            "```xml\n<memory_repairs><item><text>Mira prefers tea </text><category>preference</category></item><item text=\"Ari sails\" category=\"plot_event\" /><item><text>bad</text><category>milestone</category></item></memory_repairs>\n```",
            DynamicMemoryStructuredFallbackFormat::Xml,
        )
        .expect("xml repairs");
        assert_eq!(
            xml,
            vec![
                (
                    "Mira prefers tea".to_owned(),
                    crate::MemoryCategory::Preference
                ),
                ("Ari sails".to_owned(), crate::MemoryCategory::PlotEvent),
            ]
        );
        let json = parse_memory_repairs_from_text(
            "{\"results\":[{\"text\":\" Mira prefers tea \",\"category\":\"preference\"},{\"text\":\"\",\"category\":\"other\"}]}",
            DynamicMemoryStructuredFallbackFormat::Json,
        )
        .expect("json repairs");
        assert_eq!(
            json,
            vec![(
                "Mira prefers tea".to_owned(),
                crate::MemoryCategory::Preference
            )]
        );
        assert!(matches!(
            parse_memory_repairs_from_text("not xml", DynamicMemoryStructuredFallbackFormat::Xml),
            Err(StructuredFallbackError::InvalidXml { .. })
        ));
    }
}
