//! SillyTavern JSONL chat transcripts: a header line, then one message per
//! line with swipes for alternatives.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChatJsonlError {
    #[error("JSONL_INVALID_LINE")]
    InvalidLine,
    #[error("JSONL_INVALID_ENTRY")]
    InvalidEntry,
    #[error("JSONL_EMPTY")]
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatJsonlHeader {
    pub user_name: String,
    pub character_name: String,
    pub created_at: i64,
    pub group: bool,
    pub author_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatJsonlLine {
    pub name: String,
    pub is_user: bool,
    pub is_system: bool,
    pub created_at: i64,
    pub content: String,
    pub swipes: Option<(Vec<String>, usize)>,
}

/// UTC RFC 3339 with milliseconds, as SillyTavern writes `send_date`.
#[must_use]
pub fn chat_jsonl_send_date(created_at: i64) -> String {
    Utc.timestamp_millis_opt(created_at)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The transcript, lines joined by `\n`; a line with blank content is left
/// out.
#[must_use]
pub fn export_chat_jsonl(header: &ChatJsonlHeader, lines: &[ChatJsonlLine]) -> String {
    let mut chat_metadata = if header.group {
        json!({ "group": true })
    } else {
        json!({})
    };
    if let Some(note) = &header.author_note {
        chat_metadata["note_prompt"] = json!(note);
    }
    std::iter::once(json!({
        "user_name": header.user_name,
        "character_name": header.character_name,
        "create_date": chat_jsonl_send_date(header.created_at),
        "chat_metadata": chat_metadata,
    }))
    .chain(
        lines
            .iter()
            .filter(|line| !line.content.trim().is_empty())
            .map(|line| {
                let mut value = json!({
                    "name": line.name,
                    "is_user": line.is_user,
                    "is_system": line.is_system,
                    "send_date": chat_jsonl_send_date(line.created_at),
                    "mes": line.content,
                    "extra": {},
                    "original_avatar": "",
                });
                if let Some((swipes, selected)) = &line.swipes {
                    value["swipe_id"] = json!(selected);
                    value["swipes"] = json!(swipes);
                }
                value
            }),
    )
    .map(|value| value.to_string())
    .collect::<Vec<_>>()
    .join("\n")
}

/// A direct chat message's swipes: its variants with the selected one
/// marked, else the one matching the shown content, else the shown content
/// prepended; `None` without variants.
#[must_use]
pub fn direct_chat_swipes(
    content: &str,
    variants: &[(Option<String>, String)],
    selected_variant_id: Option<&str>,
) -> Option<(Vec<String>, usize)> {
    if variants.is_empty() {
        return None;
    }
    let mut swipes = variants.to_vec();
    let selected = selected_variant_id
        .and_then(|id| {
            swipes
                .iter()
                .position(|(variant, _)| variant.as_deref() == Some(id))
        })
        .or_else(|| swipes.iter().position(|(_, variant)| variant == content))
        .unwrap_or_else(|| {
            swipes.insert(0, (None, content.to_owned()));
            0
        });
    Some((
        swipes.into_iter().map(|(_, content)| content).collect(),
        selected,
    ))
}

/// A group chat message's shown content and swipes: the selected variant, or
/// the first, over the stored content.
#[must_use]
pub fn group_chat_content(
    content: String,
    variants: Vec<(String, String)>,
    selected_variant_id: Option<&str>,
) -> (String, Option<(Vec<String>, usize)>) {
    let selected = selected_variant_id
        .and_then(|id| variants.iter().position(|(variant, _)| variant == id))
        .unwrap_or(0);
    let shown = variants
        .get(selected)
        .map_or(content, |(_, content)| content.clone());
    let swipes = (!variants.is_empty()).then(|| {
        (
            variants.into_iter().map(|(_, content)| content).collect(),
            selected,
        )
    });
    (shown, swipes)
}

fn sanitize_filename(input: &str) -> String {
    let sanitized = input
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let trimmed = sanitized.trim_matches('_').to_lowercase();
    if trimmed.is_empty() {
        "chat".to_owned()
    } else {
        trimmed
    }
}

/// `chat_<title>_<YYYYmmdd_HHMMSS>.jsonl`, or `group_chat_…`, in UTC.
#[must_use]
pub fn chat_jsonl_filename(title: &str, group: bool, now: i64) -> String {
    let stamp = Utc
        .timestamp_millis_opt(now)
        .single()
        .unwrap_or_else(Utc::now)
        .format("%Y%m%d_%H%M%S");
    let prefix = if group { "group_chat" } else { "chat" };
    format!("{prefix}_{}_{stamp}.jsonl", sanitize_filename(title))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatJsonlRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatJsonlMessage {
    pub role: ChatJsonlRole,
    pub name: Option<String>,
    pub content: Option<String>,
    pub created_at: i64,
    pub swipes: Vec<String>,
    pub swipe_id: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatJsonl {
    pub metadata: Option<Value>,
    pub messages: Vec<ChatJsonlMessage>,
}

fn parse_created_at(value: Option<&Value>) -> Option<i64> {
    let scale = |value: i64| {
        if value < 10_000_000_000 {
            value * 1000
        } else {
            value
        }
    };
    let raw = value?;
    if let Some(value) = raw.as_i64() {
        return Some(scale(value));
    }
    let text = raw.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(value) = text.parse::<i64>() {
        return Some(scale(value));
    }
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Some(time.timestamp_millis());
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
        .map(|time| time.and_utc().timestamp_millis())
}

pub fn parse_chat_jsonl(raw: &str, now: i64) -> Result<ChatJsonl, ChatJsonlError> {
    const CONTENT_KEYS: [&str; 4] = ["mes", "content", "text", "message"];
    let mut entries = Vec::new();
    for line in raw.strip_prefix('\u{feff}').unwrap_or(raw).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_str(trimmed).map_err(|_| ChatJsonlError::InvalidLine)?;
        if !value.is_object() {
            return Err(ChatJsonlError::InvalidEntry);
        }
        entries.push(value);
    }
    if entries.is_empty() {
        return Err(ChatJsonlError::Empty);
    }
    let first = &entries[0];
    let metadata = (!CONTENT_KEYS.iter().any(|key| first.get(*key).is_some())
        && ["chat_metadata", "user_name", "character_name"]
            .iter()
            .any(|key| first.get(*key).is_some()))
    .then(|| entries.remove(0));
    let messages = entries
        .iter()
        .map(|entry| {
            let flag = |key: &str| entry.get(key).and_then(Value::as_bool).unwrap_or(false);
            let selected = entry.get("swipe_id").and_then(Value::as_u64);
            let mut swipes = Vec::new();
            let mut swipe_id = None;
            if let Some(items) = entry.get("swipes").and_then(Value::as_array) {
                for (index, item) in items.iter().enumerate() {
                    if let Some(text) = item.as_str() {
                        if selected == Some(index as u64) {
                            swipe_id = Some(swipes.len());
                        }
                        swipes.push(text.to_owned());
                    }
                }
            }
            ChatJsonlMessage {
                role: if flag("is_system") {
                    ChatJsonlRole::System
                } else if flag("is_user") {
                    ChatJsonlRole::User
                } else {
                    ChatJsonlRole::Assistant
                },
                name: entry.get("name").and_then(Value::as_str).map(str::to_owned),
                content: CONTENT_KEYS.iter().find_map(|key| {
                    entry
                        .get(*key)
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_owned)
                }),
                created_at: ["send_date", "createdAt", "timestamp", "time"]
                    .iter()
                    .find_map(|key| parse_created_at(entry.get(*key)))
                    .unwrap_or(now),
                swipes,
                swipe_id,
            }
        })
        .collect();
    let mut chat = ChatJsonl { metadata, messages };
    let speakers = chat.speakers();
    if speakers.len() > 1 {
        let mut unnamed = "Character".to_owned();
        let mut suffix = 2;
        while speakers.contains(&unnamed) {
            unnamed = format!("Character {suffix}");
            suffix += 1;
        }
        for message in &mut chat.messages {
            if message.role == ChatJsonlRole::Assistant && message.name.is_none() {
                message.name = Some(unnamed.clone());
            }
        }
    }
    Ok(chat)
}

impl ChatJsonl {
    /// The header's `character_name`, else the file stem, else
    /// `Imported Chat`.
    #[must_use]
    pub fn title(&self, file_stem: Option<&str>) -> String {
        self.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("character_name"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| file_stem.unwrap_or("Imported Chat").to_owned())
    }

    /// The header's trimmed author's note (`chat_metadata.note_prompt`), unless it is blank, holds a NUL or is too long to store.
    #[must_use]
    pub fn author_note(&self) -> Option<&str> {
        self.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("chat_metadata"))
            .and_then(|metadata| metadata.get("note_prompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|note| {
                !note.is_empty()
                    && !note.contains('\0')
                    && note.len() <= lettuce_types::limits::MAX_TEXT_BYTES
            })
    }

    /// Distinct names of assistant messages that carry one.
    #[must_use]
    pub fn speakers(&self) -> BTreeSet<String> {
        self.messages
            .iter()
            .filter(|message| message.role == ChatJsonlRole::Assistant)
            .filter_map(|message| message.name.clone())
            .collect()
    }

    /// More than one assistant speaker.
    #[must_use]
    pub fn is_group(&self) -> bool {
        self.speakers().len() > 1
    }

    /// Assistant message counts per name (`Character` when unnamed), as the
    /// inspection lists participants.
    #[must_use]
    pub fn participant_counts(&self) -> BTreeMap<String, i64> {
        let mut counts = BTreeMap::new();
        for message in self
            .messages
            .iter()
            .filter(|message| message.role == ChatJsonlRole::Assistant)
        {
            *counts
                .entry(
                    message
                        .name
                        .clone()
                        .unwrap_or_else(|| "Character".to_owned()),
                )
                .or_insert(0) += 1;
        }
        counts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ChatImportRepositoryError {
    #[error("the imported chat conflicts with stored data")]
    Conflict,
    #[error("the imported chat is invalid: {reason}")]
    InvalidInput { reason: &'static str },
    #[error("chat import storage failed: {reason}")]
    Storage { reason: &'static str },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_utf8_signature_does_not_hide_the_transcript_header() {
        let raw = "\u{feff}{\"character_name\":\"Ada\"}\n{\"mes\":\"Hi\"}";
        let chat = parse_chat_jsonl(raw, 0).expect("transcript");
        assert_eq!(chat.title(None), "Ada");
        assert_eq!(chat.messages.len(), 1);
    }

    #[test]
    fn a_first_message_with_a_character_name_and_content_is_not_a_header() {
        let chat =
            parse_chat_jsonl(r#"{"character_name":"Ada","content":"Hi"}"#, 0).expect("transcript");
        assert_eq!(chat.messages.len(), 1);
        assert_eq!(chat.messages[0].content.as_deref(), Some("Hi"));
    }

    #[test]
    fn an_unnamed_speaker_does_not_merge_into_a_named_character() {
        let raw = [
            r#"{"name":"Character","mes":"One"}"#,
            r#"{"name":"Ada","mes":"Two"}"#,
            r#"{"mes":"Three"}"#,
        ]
        .join("\n");
        let chat = parse_chat_jsonl(&raw, 0).expect("transcript");
        assert_eq!(chat.speakers().len(), 3);
        assert_eq!(chat.participant_counts()["Character"], 1);
    }

    #[test]
    fn missing_swipes_do_not_shift_the_selection_to_another_reply() {
        let raw = r#"{"mes":"Two","swipes":[null,"Two","Three"],"swipe_id":1}"#;
        let chat = parse_chat_jsonl(raw, 0).expect("transcript");
        assert_eq!(chat.messages[0].swipes, ["Two", "Three"]);
        assert_eq!(chat.messages[0].swipe_id, Some(0));
    }

    #[test]
    fn timestamps_match_sillytavern() {
        assert_eq!(chat_jsonl_send_date(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            parse_created_at(Some(&json!(chat_jsonl_send_date(0)))),
            Some(0)
        );
        assert_eq!(parse_created_at(Some(&json!(5))), Some(5_000));
        assert_eq!(
            parse_created_at(Some(&json!("2026-01-02 03:04:05"))),
            Some(1_767_323_045_000)
        );
    }

    #[test]
    fn a_transcript_round_trips_with_swipes() {
        let swipes = direct_chat_swipes(
            "Second",
            &[
                (Some("a".into()), "First".into()),
                (Some("b".into()), "Second".into()),
            ],
            Some("b"),
        );
        assert_eq!(
            swipes,
            Some((vec!["First".to_owned(), "Second".to_owned()], 1))
        );
        assert_eq!(
            direct_chat_swipes("Shown", &[(Some("a".into()), "Other".into())], None),
            Some((vec!["Shown".to_owned(), "Other".to_owned()], 0))
        );
        let raw = export_chat_jsonl(
            &ChatJsonlHeader {
                user_name: "User".into(),
                character_name: "Ada".into(),
                created_at: 0,
                group: false,
                author_note: Some("Keep \"replies\"\nshort".into()),
            },
            &[
                ChatJsonlLine {
                    name: "User".into(),
                    is_user: true,
                    is_system: false,
                    created_at: 1_000,
                    content: "Hi".into(),
                    swipes: None,
                },
                ChatJsonlLine {
                    name: "Ada".into(),
                    is_user: false,
                    is_system: false,
                    created_at: 2_000,
                    content: "  ".into(),
                    swipes: None,
                },
                ChatJsonlLine {
                    name: "Ada".into(),
                    is_user: false,
                    is_system: false,
                    created_at: 3_000,
                    content: "Second".into(),
                    swipes,
                },
            ],
        );
        let lines = raw.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            r#"{"character_name":"Ada","chat_metadata":{"note_prompt":"Keep \"replies\"\nshort"},"create_date":"1970-01-01T00:00:00.000Z","user_name":"User"}"#
        );
        assert_eq!(
            lines[1],
            r#"{"extra":{},"is_system":false,"is_user":true,"mes":"Hi","name":"User","original_avatar":"","send_date":"1970-01-01T00:00:01.000Z"}"#
        );
        let parsed = parse_chat_jsonl(&raw, 99).expect("parse");
        assert!(parsed.metadata.is_some());
        assert_eq!(parsed.author_note(), Some("Keep \"replies\"\nshort"));
        let note = |note: &str| {
            let header = format!(r#"{{"chat_metadata":{{"note_prompt":{note}}}}}"#);
            parse_chat_jsonl(&header, 0)
                .expect("parse")
                .author_note()
                .map(str::to_owned)
        };
        assert_eq!(note(r#""  short \n""#).as_deref(), Some("short"));
        for dropped in [r#""  ""#, r#""\u0000 short""#, "7"] {
            assert_eq!(note(dropped), None);
        }
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].role, ChatJsonlRole::User);
        assert_eq!(parsed.messages[1].swipes.len(), 2);
        assert_eq!(parsed.messages[1].swipe_id, Some(1));
        assert_eq!(parsed.title(Some("file")), "Ada");
        assert!(!parsed.is_group());
    }

    #[test]
    fn group_content_and_inspection_follow_the_old_rules() {
        let (shown, swipes) = group_chat_content(
            "stored".into(),
            vec![("a".into(), "one".into()), ("b".into(), "two".into())],
            Some("b"),
        );
        assert_eq!(shown, "two");
        assert_eq!(swipes, Some((vec!["one".to_owned(), "two".to_owned()], 1)));
        let parsed = parse_chat_jsonl(
            "{\"name\":\"A\",\"mes\":\"x\"}\n{\"name\":\"B\",\"mes\":\"y\",\"send_date\":\"bad\"}\n{\"is_system\":true,\"text\":\"z\"}",
            42,
        )
        .expect("parse");
        assert!(parsed.metadata.is_none());
        assert!(parsed.is_group());
        assert_eq!(parsed.messages[1].created_at, 42);
        assert_eq!(parsed.messages[2].role, ChatJsonlRole::System);
        assert_eq!(parsed.title(None), "Imported Chat");
        assert_eq!(parse_chat_jsonl("[]", 0), Err(ChatJsonlError::InvalidEntry));
        assert_eq!(parse_chat_jsonl("  \n", 0), Err(ChatJsonlError::Empty));
        assert_eq!(parse_chat_jsonl("{", 0), Err(ChatJsonlError::InvalidLine));
        assert_eq!(
            chat_jsonl_filename(" My Chat! ", true, 0),
            "group_chat_my_chat_19700101_000000.jsonl"
        );
    }
}
