//! Lorebook records, keyword matching, activation previews, and explanation
//! data.

use std::cmp::Ordering;

use lettuce_types::{
    AssetId, CharacterId, ConversationId, ConversationStarterId, GroupId, LorebookEntryId,
    LorebookId, Page, PageRequest, PersonaId, Revision, TimestampMillis,
};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};

use crate::prompt::{
    LifecycleFilter, LifecycleStatus, MAX_AUTHORED_BYTES, MAX_PROSE_BYTES, validate_label,
    validate_prose,
};

pub const MAX_ACTIVE_LOREBOOK_CONTENT_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum DetectionPolicy {
    #[default]
    RecentMessageWindow,
    LatestUserMessage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum KeywordMatchMode {
    #[default]
    Literal,
    Regex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum LorebookBehaviorVersion {
    #[default]
    LegacyV1,
    DeterministicV2,
}

/// How an entry's secondary keywords gate a primary keyword match. The four
/// modes mirror SillyTavern's `selectiveLogic` values 0 to 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SecondaryKeywordLogic {
    /// At least one secondary keyword matches.
    #[default]
    AndAny,
    /// Not every secondary keyword matches.
    NotAll,
    /// No secondary keyword matches.
    NotAny,
    /// Every secondary keyword matches.
    AndAll,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lorebook {
    pub id: LorebookId,
    pub status: LifecycleStatus,
    pub name: String,
    pub detection_policy: DetectionPolicy,
    pub icon_asset_id: Option<AssetId>,
    pub behavior_version: LorebookBehaviorVersion,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LorebookEntry {
    pub id: LorebookEntryId,
    pub lorebook_id: LorebookId,
    pub title: String,
    pub enabled: bool,
    pub always_active: bool,
    pub keywords: Vec<String>,
    #[serde(default)]
    pub secondary_keywords: Vec<String>,
    #[serde(default)]
    pub secondary_logic: SecondaryKeywordLogic,
    pub case_sensitive: bool,
    pub match_mode: KeywordMatchMode,
    pub content: String,
    pub priority: i32,
    pub ordinal: u32,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

/// Adapter-owned fields (identity, parent, ordinal, revision, and timestamps)
/// are intentionally absent from authored lorebook entry drafts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LorebookEntryDraft {
    pub title: String,
    pub enabled: bool,
    pub always_active: bool,
    pub keywords: Vec<String>,
    #[serde(default)]
    pub secondary_keywords: Vec<String>,
    #[serde(default)]
    pub secondary_logic: SecondaryKeywordLogic,
    pub case_sensitive: bool,
    pub match_mode: KeywordMatchMode,
    pub content: String,
    pub priority: i32,
}

impl LorebookEntryDraft {
    pub fn validate(&self) -> Result<(), LorebookValidationError> {
        validate_entry_fields(
            &self.title,
            &self.keywords,
            &self.secondary_keywords,
            self.match_mode,
            self.case_sensitive,
            &self.content,
        )
    }
}

impl From<LorebookEntry> for LorebookEntryDraft {
    fn from(entry: LorebookEntry) -> Self {
        Self {
            title: entry.title,
            enabled: entry.enabled,
            always_active: entry.always_active,
            keywords: entry.keywords,
            secondary_keywords: entry.secondary_keywords,
            secondary_logic: entry.secondary_logic,
            case_sensitive: entry.case_sensitive,
            match_mode: entry.match_mode,
            content: entry.content,
            priority: entry.priority,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LorebookMetadataDraft {
    pub name: String,
    pub detection_policy: DetectionPolicy,
    pub icon_asset_id: Option<AssetId>,
    pub behavior_version: LorebookBehaviorVersion,
}

impl LorebookMetadataDraft {
    pub fn validate(&self) -> Result<(), LorebookValidationError> {
        validate_label(&self.name, "lorebook name")?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LorebookDetails {
    pub book: Lorebook,
    pub entries: Vec<LorebookEntry>,
}

impl LorebookDetails {
    pub fn validate(&self) -> Result<(), LorebookValidationError> {
        self.book.validate()?;
        validate_entries(self.book.id, &self.entries)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum LorebookEntryInsertionTarget {
    Append,
    At(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum LorebookEntryMutation {
    Add {
        draft: LorebookEntryDraft,
        target: LorebookEntryInsertionTarget,
    },
    Update {
        entry_id: LorebookEntryId,
        draft: LorebookEntryDraft,
    },
    Remove {
        entry_id: LorebookEntryId,
    },
    Replace {
        drafts: Vec<LorebookEntryDraft>,
    },
    Reorder {
        entry_id: LorebookEntryId,
        target_index: usize,
    },
}

impl LorebookEntryMutation {
    pub fn validate(&self) -> Result<(), LorebookValidationError> {
        match self {
            Self::Add { draft, .. } | Self::Update { draft, .. } => draft.validate(),
            Self::Replace { drafts } => validate_entry_drafts(drafts),
            Self::Remove { .. } | Self::Reorder { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LorebookValidationError {
    #[error("{0}")]
    Prompt(#[from] crate::prompt::PromptValidationError),
    #[error("lorebook authored payload exceeds 64 MiB")]
    AuthoredPayloadTooLarge,
    #[error("keyword exceeds the 8 MiB limit")]
    KeywordTooLarge,
    #[error("regex keyword is invalid: {0}")]
    InvalidRegex(String),
    #[error("lorebook entry belongs to a different book")]
    WrongBook,
    #[error("lorebook entries contain duplicate ids")]
    DuplicateEntry,
    #[error("lorebook entries must have contiguous zero-based ordinals")]
    InvalidOrdering,
    #[error("lorebook entry insertion target is outside the list")]
    InvalidTarget,
    #[error("lorebook revision must be at least one")]
    ZeroRevision,
    #[error("lorebook created_at must not be later than updated_at")]
    InvalidTimestampOrder,
}

impl Lorebook {
    pub fn validate(&self) -> Result<(), LorebookValidationError> {
        validate_label(&self.name, "lorebook name")?;
        if self.revision.get() == 0 {
            return Err(LorebookValidationError::ZeroRevision);
        }
        if self.created_at > self.updated_at {
            return Err(LorebookValidationError::InvalidTimestampOrder);
        }
        Ok(())
    }
}

impl LorebookEntry {
    pub fn validate(&self) -> Result<(), LorebookValidationError> {
        if self.revision.get() == 0 {
            return Err(LorebookValidationError::ZeroRevision);
        }
        if self.created_at > self.updated_at {
            return Err(LorebookValidationError::InvalidTimestampOrder);
        }
        validate_entry_fields(
            &self.title,
            &self.keywords,
            &self.secondary_keywords,
            self.match_mode,
            self.case_sensitive,
            &self.content,
        )
    }
}

fn validate_entry_fields(
    title: &str,
    keywords: &[String],
    secondary_keywords: &[String],
    match_mode: KeywordMatchMode,
    case_sensitive: bool,
    content: &str,
) -> Result<(), LorebookValidationError> {
    validate_prose(title, "lorebook entry title")?;
    validate_prose(content, "lorebook entry content")?;
    if keywords
        .iter()
        .chain(secondary_keywords)
        .any(|keyword| keyword.len() > MAX_PROSE_BYTES)
    {
        return Err(LorebookValidationError::KeywordTooLarge);
    }
    if match_mode == KeywordMatchMode::Regex {
        for keyword in keywords.iter().chain(secondary_keywords) {
            validate_regex_keyword(keyword, case_sensitive)?;
        }
    }
    Ok(())
}

fn validate_entry_drafts(drafts: &[LorebookEntryDraft]) -> Result<(), LorebookValidationError> {
    let mut authored_bytes = 0_usize;
    for draft in drafts {
        draft.validate()?;
        authored_bytes = authored_bytes
            .checked_add(draft.title.len())
            .and_then(|value| value.checked_add(draft.content.len()))
            .and_then(|value| {
                draft
                    .keywords
                    .iter()
                    .chain(&draft.secondary_keywords)
                    .try_fold(value, |total, keyword| total.checked_add(keyword.len()))
            })
            .ok_or(LorebookValidationError::AuthoredPayloadTooLarge)?;
        if authored_bytes > MAX_AUTHORED_BYTES {
            return Err(LorebookValidationError::AuthoredPayloadTooLarge);
        }
    }
    Ok(())
}

pub fn validate_entries(
    lorebook_id: LorebookId,
    entries: &[LorebookEntry],
) -> Result<(), LorebookValidationError> {
    let mut ids = std::collections::HashSet::with_capacity(entries.len());
    let mut authored_bytes = 0_usize;
    for (ordinal, entry) in entries.iter().enumerate() {
        entry.validate()?;
        if entry.lorebook_id != lorebook_id {
            return Err(LorebookValidationError::WrongBook);
        }
        if !ids.insert(entry.id) {
            return Err(LorebookValidationError::DuplicateEntry);
        }
        if entry.ordinal as usize != ordinal {
            return Err(LorebookValidationError::InvalidOrdering);
        }
        authored_bytes = authored_bytes
            .checked_add(entry.title.len())
            .and_then(|value| value.checked_add(entry.content.len()))
            .and_then(|value| {
                entry
                    .keywords
                    .iter()
                    .chain(&entry.secondary_keywords)
                    .try_fold(value, |total, keyword| total.checked_add(keyword.len()))
            })
            .ok_or(LorebookValidationError::AuthoredPayloadTooLarge)?;
        if authored_bytes > MAX_AUTHORED_BYTES {
            return Err(LorebookValidationError::AuthoredPayloadTooLarge);
        }
    }
    Ok(())
}

fn contains_unsegmented_script(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x0E00..=0x0E7F // Thai
                | 0x0E80..=0x0EFF // Lao
                | 0x1000..=0x109F // Myanmar
                | 0x1780..=0x17FF // Khmer
                | 0x3040..=0x30FF // Hiragana and Katakana
                | 0x3400..=0x4DBF // CJK extension A
                | 0x4E00..=0x9FFF // CJK unified ideographs
                | 0xAC00..=0xD7AF // Hangul
                | 0xF900..=0xFAFF // CJK compatibility ideographs
        )
    })
}

/// Lowercases for case-insensitive matching and treats the Turkish and
/// Azerbaijani I, İ and ı as i, which plain lowercasing turns into different
/// letters or `i` with a combining dot.
fn fold_case(value: &str) -> String {
    value
        .to_lowercase()
        .replace("i\u{307}", "i")
        .replace('ı', "i")
}

fn normalize_literal(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || character.is_whitespace() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Matches one keyword using the punctuation, word-boundary, wildcard, CJK
/// and regex rules.
pub(crate) fn keyword_matches(
    keyword: &str,
    text: &str,
    case_sensitive: bool,
) -> Result<bool, LorebookValidationError> {
    keyword_matches_with_mode(keyword, text, case_sensitive, KeywordMatchMode::Literal)
}

pub fn keyword_matches_with_mode(
    keyword: &str,
    text: &str,
    case_sensitive: bool,
    mode: KeywordMatchMode,
) -> Result<bool, LorebookValidationError> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Ok(false);
    }
    if mode == KeywordMatchMode::Regex {
        if case_sensitive {
            return Ok(compile_regex(keyword, true)?.is_match(text));
        }
        let regex = compile_regex(keyword, false)?;
        let folded = compile_regex(&keyword.replace(['İ', 'ı'], "i"), false)?;
        return Ok(regex.is_match(text) || folded.is_match(&fold_case(text)));
    }
    let search_keyword = if case_sensitive {
        keyword.to_owned()
    } else {
        fold_case(keyword)
    };
    let search_text = if case_sensitive {
        text.to_owned()
    } else {
        fold_case(text)
    };
    if let Some(matched) = crate::lorebook_pattern::phrase_pattern_matches(
        &search_keyword,
        &normalize_literal(&search_text),
        normalize_literal,
        contains_unsegmented_script,
    ) {
        return Ok(matched);
    }

    if let Some(prefix) = search_keyword.strip_suffix('*') {
        if prefix.is_empty() {
            return Ok(false);
        }
        let normalized_text = normalize_literal(&search_text);
        if contains_unsegmented_script(prefix) || contains_unsegmented_script(&normalized_text) {
            return Ok(normalized_text.contains(prefix));
        }
        return Ok(normalized_text
            .split_whitespace()
            .any(|word| word.starts_with(prefix)));
    }

    let normalized_keyword = normalize_literal(&search_keyword);
    let normalized_text = normalize_literal(&search_text);
    if contains_unsegmented_script(&normalized_keyword)
        || contains_unsegmented_script(&normalized_text)
    {
        return Ok(normalized_text.contains(&normalized_keyword));
    }
    if normalized_keyword.contains(' ') {
        return Ok(normalized_text.contains(&normalized_keyword));
    }
    Ok(normalized_text
        .split_whitespace()
        .any(|word| word == normalized_keyword))
}

/// A regular expression equivalent to a literal keyword, for exporting to
/// formats that only know plain keys and `/regex/` keys.
#[must_use]
pub fn literal_keyword_regex(keyword: &str, case_sensitive: bool) -> String {
    let keyword = if case_sensitive {
        keyword.to_owned()
    } else {
        fold_case(keyword)
    };
    crate::lorebook_pattern::literal_regex(&keyword, normalize_literal, contains_unsegmented_script)
}

pub use crate::lorebook_pattern::is_phrase_pattern;

pub fn validate_regex_keyword(
    keyword: &str,
    case_sensitive: bool,
) -> Result<(), LorebookValidationError> {
    compile_regex(keyword.trim(), case_sensitive).map(|_| ())
}

fn compile_regex(
    keyword: &str,
    case_sensitive: bool,
) -> Result<regex::Regex, LorebookValidationError> {
    RegexBuilder::new(keyword)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|error| LorebookValidationError::InvalidRegex(error.to_string()))
}

/// The outcome of matching one entry's keyword lists against a context.
///
/// `secondary_met` is true when the entry has no usable secondary keywords or
/// when its secondary condition holds. Blank secondary keywords are ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryKeywordMatch {
    pub matched_keywords: Vec<String>,
    pub matched_secondary_keywords: Vec<String>,
    pub secondary_met: bool,
}

impl EntryKeywordMatch {
    /// A keyword entry fires when a primary keyword matched and the secondary
    /// condition holds.
    #[must_use]
    pub fn fires(&self, has_keywords: bool) -> bool {
        has_keywords && !self.matched_keywords.is_empty() && self.secondary_met
    }
}

fn matching_keywords(
    keywords: &[String],
    context: &str,
    case_sensitive: bool,
    match_mode: KeywordMatchMode,
) -> Vec<String> {
    keywords
        .iter()
        .filter(|keyword| {
            keyword_matches_with_mode(keyword, context, case_sensitive, match_mode).unwrap_or(false)
        })
        .cloned()
        .collect()
}

/// Shared by every matcher: matches the primary keywords, then evaluates the
/// secondary condition with the entry's case sensitivity and match mode.
pub fn match_entry_keywords(
    keywords: &[String],
    secondary_keywords: &[String],
    secondary_logic: SecondaryKeywordLogic,
    context: &str,
    case_sensitive: bool,
    match_mode: KeywordMatchMode,
) -> EntryKeywordMatch {
    let matched_keywords = matching_keywords(keywords, context, case_sensitive, match_mode);
    let usable_secondary = secondary_keywords
        .iter()
        .filter(|keyword| !keyword.trim().is_empty())
        .count();
    let matched_secondary_keywords =
        matching_keywords(secondary_keywords, context, case_sensitive, match_mode);
    let matched_secondary = matched_secondary_keywords.len();
    let secondary_met = if usable_secondary == 0 {
        true
    } else {
        match secondary_logic {
            SecondaryKeywordLogic::AndAny => matched_secondary > 0,
            SecondaryKeywordLogic::NotAll => matched_secondary < usable_secondary,
            SecondaryKeywordLogic::NotAny => matched_secondary == 0,
            SecondaryKeywordLogic::AndAll => matched_secondary == usable_secondary,
        }
    };
    EntryKeywordMatch {
        matched_keywords,
        matched_secondary_keywords,
        secondary_met,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookEntryMatch {
    pub entry: LorebookEntry,
    pub matched_keywords: Vec<String>,
    pub matched_secondary_keywords: Vec<String>,
    pub always_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookActivation {
    pub entries: Vec<LorebookEntry>,
    pub matches: Vec<LorebookEntryMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookEntryExplanation {
    pub entry_id: LorebookEntryId,
    pub active: bool,
    pub reason: &'static str,
    pub matched_keywords: Vec<String>,
    pub matched_secondary_keywords: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookExplanation {
    pub lorebook_id: LorebookId,
    pub policy: DetectionPolicy,
    pub entries: Vec<LorebookEntryExplanation>,
}

/// Matches entries against a turn. `scan_depth` is how many of the latest
/// messages a `RecentMessageWindow` book searches.
#[derive(Debug, Clone, Copy)]
pub struct LorebookMatcher {
    scan_depth: usize,
}

impl LorebookMatcher {
    #[must_use]
    pub const fn new(scan_depth: usize) -> Self {
        Self { scan_depth }
    }

    pub fn activate(
        &self,
        book: &Lorebook,
        entries: &[LorebookEntry],
        recent_messages: &[String],
        latest_user_message: Option<&str>,
    ) -> Result<LorebookActivation, LorebookValidationError> {
        book.validate()?;
        validate_entries(book.id, entries)?;
        let context = context_owned(
            book.detection_policy,
            recent_messages,
            latest_user_message,
            self.scan_depth,
        )?;
        let mut matches = Vec::new();
        for entry in entries.iter().filter(|entry| entry.enabled) {
            let outcome = match_entry_keywords(
                &entry.keywords,
                &entry.secondary_keywords,
                entry.secondary_logic,
                &context,
                entry.case_sensitive,
                entry.match_mode,
            );
            if entry.always_active || outcome.fires(!entry.keywords.is_empty()) {
                matches.push(LorebookEntryMatch {
                    entry: entry.clone(),
                    matched_keywords: outcome.matched_keywords,
                    matched_secondary_keywords: outcome.matched_secondary_keywords,
                    always_active: entry.always_active,
                });
            }
        }
        // Legacy V1 ignores priority. Deterministic V2 currently retains this
        // ordering until the unresolved product decision makes priority live.
        matches.sort_by(compare_matches);
        let entries = matches
            .iter()
            .map(|matched| matched.entry.clone())
            .collect();
        Ok(LorebookActivation { entries, matches })
    }

    pub fn explain(
        &self,
        book: &Lorebook,
        entries: &[LorebookEntry],
        recent_messages: &[String],
        latest_user_message: Option<&str>,
    ) -> Result<LorebookExplanation, LorebookValidationError> {
        book.validate()?;
        validate_entries(book.id, entries)?;
        let context = context_owned(
            book.detection_policy,
            recent_messages,
            latest_user_message,
            self.scan_depth,
        )?;
        let entries = entries
            .iter()
            .map(|entry| {
                let outcome = match_entry_keywords(
                    &entry.keywords,
                    &entry.secondary_keywords,
                    entry.secondary_logic,
                    &context,
                    entry.case_sensitive,
                    entry.match_mode,
                );
                let (active, reason) = if !entry.enabled {
                    (false, "disabled")
                } else if entry.always_active {
                    (true, "always_active")
                } else if entry.keywords.is_empty() {
                    (false, "no_keywords")
                } else if outcome.matched_keywords.is_empty() {
                    (false, "no_keyword_match")
                } else if !outcome.secondary_met {
                    (false, "secondary_not_met")
                } else {
                    (true, "keyword_match")
                };
                LorebookEntryExplanation {
                    entry_id: entry.id,
                    active,
                    reason,
                    matched_keywords: outcome.matched_keywords,
                    matched_secondary_keywords: outcome.matched_secondary_keywords,
                }
            })
            .collect();
        Ok(LorebookExplanation {
            lorebook_id: book.id,
            policy: book.detection_policy,
            entries,
        })
    }

    pub fn preview(
        &self,
        book: &Lorebook,
        entries: &[LorebookEntry],
        recent_messages: &[String],
        latest_user_message: Option<&str>,
    ) -> Result<LorebookPreview, LorebookValidationError> {
        let activation = self.activate(book, entries, recent_messages, latest_user_message)?;
        let content = format_lorebook_for_prompt(&activation.entries);
        Ok(LorebookPreview {
            activation,
            content,
        })
    }
}

fn context_owned(
    policy: DetectionPolicy,
    recent_messages: &[String],
    latest_user_message: Option<&str>,
    scan_depth: usize,
) -> Result<String, LorebookValidationError> {
    match policy {
        DetectionPolicy::LatestUserMessage => {
            Ok(latest_user_message.unwrap_or_default().to_owned())
        }
        DetectionPolicy::RecentMessageWindow => {
            let messages = recent_messages
                .iter()
                .rev()
                .take(scan_depth)
                .collect::<Vec<_>>();
            Ok(messages
                .into_iter()
                .rev()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n"))
        }
    }
}

fn compare_matches(left: &LorebookEntryMatch, right: &LorebookEntryMatch) -> Ordering {
    left.entry
        .ordinal
        .cmp(&right.entry.ordinal)
        .then_with(|| left.entry.created_at.cmp(&right.entry.created_at))
}

pub fn format_lorebook_for_prompt(entries: &[LorebookEntry]) -> String {
    entries
        .iter()
        .map(|entry| entry.content.trim())
        .filter(|content| !content.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookPreview {
    pub activation: LorebookActivation,
    pub content: String,
}

/// Provenance is typed here instead of referring to character/group crates;
/// this keeps context independent while still identifying every source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum LorebookSourceProvenance {
    Character {
        id: CharacterId,
    },
    Persona {
        id: PersonaId,
    },
    Group {
        id: GroupId,
    },
    Starter {
        character_id: CharacterId,
        starter_id: ConversationStarterId,
    },
    /// A conversation's own selection of books.
    Conversation {
        id: ConversationId,
    },
}

/// Sources must already be in the caller's binding/source order. The resolver
/// preserves that order only as the final tie-break after entry ordinal and
/// creation-time ordering. `details: None` is an unresolved ID, not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookActivationSource {
    pub provenance: LorebookSourceProvenance,
    pub lorebook_id: LorebookId,
    pub details: Option<LorebookDetails>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLorebookSource {
    pub provenance: LorebookSourceProvenance,
    pub lorebook_id: LorebookId,
    pub name: String,
    pub book_revision: Revision,
    pub source_order: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LorebookSourceSkipReason {
    Missing,
    Archived,
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLorebookSource {
    pub provenance: LorebookSourceProvenance,
    pub lorebook_id: LorebookId,
    pub reason: LorebookSourceSkipReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLorebookEntry {
    pub entry: LorebookEntry,
    pub source: ResolvedLorebookSource,
    pub matched_keywords: Vec<String>,
    pub matched_secondary_keywords: Vec<String>,
    pub always_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiLorebookActivation {
    pub entries: Vec<ResolvedLorebookEntry>,
    pub sources: Vec<ResolvedLorebookSource>,
    pub skipped: Vec<SkippedLorebookSource>,
}

/// The immutable entry shape carried by a conversation lorebook snapshot.
///
/// Snapshot entries intentionally do not contain a live entry revision or
/// timestamps: the snapshot envelope's root revision is the only revision
/// available for this document.  The fields mirror `LorebookEntryV1` in the
/// conversations crate so context can remain independent of that crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookSnapshotActivationEntry {
    pub entry_id: LorebookEntryId,
    pub title: String,
    pub enabled: bool,
    pub always_active: bool,
    pub keywords: Vec<String>,
    pub secondary_keywords: Vec<String>,
    pub secondary_logic: SecondaryKeywordLogic,
    pub case_sensitive: bool,
    pub match_mode: KeywordMatchMode,
    pub content: String,
    pub priority: i32,
    pub ordinal: u32,
}

/// One ordered lorebook document supplied by a conversation snapshot.
///
/// `source_order` is supplied by the binding resolver.  It is deliberately
/// not inferred from the vector position because an application may combine
/// ordered sources from more than one snapshot selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookSnapshotActivationSource {
    pub lorebook_id: LorebookId,
    pub root_revision: Revision,
    pub source_order: usize,
    pub detection_policy: DetectionPolicy,
    pub behavior_version: LorebookBehaviorVersion,
    pub entries: Vec<LorebookSnapshotActivationEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLorebookSnapshotSource {
    pub lorebook_id: LorebookId,
    pub root_revision: Revision,
    pub source_order: usize,
    pub detection_policy: DetectionPolicy,
    pub behavior_version: LorebookBehaviorVersion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLorebookSnapshotEntry {
    pub entry: LorebookSnapshotActivationEntry,
    pub source: ResolvedLorebookSnapshotSource,
    pub matched_keywords: Vec<String>,
    pub matched_secondary_keywords: Vec<String>,
    pub always_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiLorebookSnapshotActivation {
    pub entries: Vec<ResolvedLorebookSnapshotEntry>,
    pub sources: Vec<ResolvedLorebookSnapshotSource>,
    /// IDs of books which contributed at least one activated entry, in the
    /// same deterministic order as `entries`.
    pub activated_lorebook_ids: Vec<LorebookId>,
    /// Exact snapshot entry IDs which contributed to this activation.
    pub activated_entry_ids: Vec<LorebookEntryId>,
}

fn validate_snapshot_entry(
    entry: &LorebookSnapshotActivationEntry,
) -> Result<(), LorebookValidationError> {
    validate_entry_fields(
        &entry.title,
        &entry.keywords,
        &entry.secondary_keywords,
        entry.match_mode,
        entry.case_sensitive,
        &entry.content,
    )
}

fn validate_snapshot_source(
    source: &LorebookSnapshotActivationSource,
) -> Result<(), LorebookValidationError> {
    if source.root_revision.get() == 0 {
        return Err(LorebookValidationError::ZeroRevision);
    }
    let mut ids = std::collections::HashSet::with_capacity(source.entries.len());
    let mut authored_bytes = 0_usize;
    for (ordinal, entry) in source.entries.iter().enumerate() {
        validate_snapshot_entry(entry)?;
        if !ids.insert(entry.entry_id) {
            return Err(LorebookValidationError::DuplicateEntry);
        }
        if entry.ordinal as usize != ordinal {
            return Err(LorebookValidationError::InvalidOrdering);
        }
        authored_bytes = authored_bytes
            .checked_add(entry.title.len())
            .and_then(|value| value.checked_add(entry.content.len()))
            .and_then(|value| {
                entry
                    .keywords
                    .iter()
                    .chain(&entry.secondary_keywords)
                    .try_fold(value, |total, keyword| total.checked_add(keyword.len()))
            })
            .ok_or(LorebookValidationError::AuthoredPayloadTooLarge)?;
        if authored_bytes > MAX_AUTHORED_BYTES {
            return Err(LorebookValidationError::AuthoredPayloadTooLarge);
        }
    }
    Ok(())
}

/// Resolve lorebook activation directly from frozen conversation documents.
///
/// This is intentionally separate from `resolve_lorebook_activation`: a
/// conversation document has no entry timestamps or live lifecycle state, so
/// manufacturing `Lorebook`/`LorebookEntry` values would make replay depend on
/// data which was not actually captured.  Matching itself still goes through
/// the same keyword helper and context-window rules.
pub fn resolve_lorebook_snapshot_activation(
    sources: &[LorebookSnapshotActivationSource],
    recent_messages: &[String],
    latest_user_message: Option<&str>,
    scan_depth: usize,
) -> Result<MultiLorebookSnapshotActivation, MultiLorebookActivationError> {
    let mut seen_books = std::collections::HashSet::with_capacity(sources.len());
    let mut resolved_sources = Vec::new();
    let mut active_entries = Vec::new();
    let mut active_content_bytes = 0_usize;
    for source in sources {
        if !seen_books.insert(source.lorebook_id) {
            continue;
        }
        validate_snapshot_source(source)?;
        let resolved_source = ResolvedLorebookSnapshotSource {
            lorebook_id: source.lorebook_id,
            root_revision: source.root_revision,
            source_order: source.source_order,
            detection_policy: source.detection_policy,
            behavior_version: source.behavior_version,
        };
        let context = context_owned(
            source.detection_policy,
            recent_messages,
            latest_user_message,
            scan_depth,
        )?;
        for entry in source.entries.iter().filter(|entry| entry.enabled) {
            let outcome = match_entry_keywords(
                &entry.keywords,
                &entry.secondary_keywords,
                entry.secondary_logic,
                &context,
                entry.case_sensitive,
                entry.match_mode,
            );
            if !entry.always_active && !outcome.fires(!entry.keywords.is_empty()) {
                continue;
            }
            if active_content_bytes.saturating_add(entry.content.len())
                > MAX_ACTIVE_LOREBOOK_CONTENT_BYTES
            {
                return Err(MultiLorebookActivationError::ActiveContentTooLarge);
            }
            active_content_bytes += entry.content.len();
            active_entries.push((
                resolved_source.clone(),
                ResolvedLorebookSnapshotEntry {
                    entry: entry.clone(),
                    source: resolved_source.clone(),
                    matched_keywords: outcome.matched_keywords,
                    matched_secondary_keywords: outcome.matched_secondary_keywords,
                    always_active: entry.always_active,
                },
            ));
        }
        resolved_sources.push(resolved_source);
    }

    // Snapshot entries have no created_at. Source order is the binding order;
    // ordinal is the stable order captured inside each book. IDs only break a
    // malformed-but-accepted source-order tie deterministically.
    active_entries.sort_by(|left, right| {
        left.0
            .source_order
            .cmp(&right.0.source_order)
            .then_with(|| left.1.entry.ordinal.cmp(&right.1.entry.ordinal))
            .then_with(|| left.0.lorebook_id.cmp(&right.0.lorebook_id))
            .then_with(|| left.1.entry.entry_id.cmp(&right.1.entry.entry_id))
    });
    let entries = active_entries
        .into_iter()
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>();
    let mut activated_lorebook_ids = Vec::new();
    let mut activated_entry_ids = Vec::with_capacity(entries.len());
    for entry in &entries {
        activated_entry_ids.push(entry.entry.entry_id);
        if activated_lorebook_ids.last() != Some(&entry.source.lorebook_id) {
            activated_lorebook_ids.push(entry.source.lorebook_id);
        }
    }
    Ok(MultiLorebookSnapshotActivation {
        entries,
        sources: resolved_sources,
        activated_lorebook_ids,
        activated_entry_ids,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MultiLorebookActivationError {
    #[error("active lorebook content exceeds the 4 MiB bound")]
    ActiveContentTooLarge,
    #[error("lorebook validation failed: {0}")]
    Invalid(#[from] LorebookValidationError),
}

/// Activates an ordered set of books without knowing anything about an
/// inference engine or conversation. Missing and archived books are reported
/// as skipped sources. Duplicate book IDs keep the first source deterministically.
/// LegacyV1 ordering is global: entry ordinal, creation time, then source order;
/// priority is metadata and never participates in this function.
pub fn resolve_lorebook_activation(
    sources: &[LorebookActivationSource],
    recent_messages: &[String],
    latest_user_message: Option<&str>,
    scan_depth: usize,
) -> Result<MultiLorebookActivation, MultiLorebookActivationError> {
    let matcher = LorebookMatcher::new(scan_depth);
    let mut seen_books = std::collections::HashSet::with_capacity(sources.len());
    let mut resolved_sources = Vec::new();
    let mut skipped = Vec::new();
    let mut active_entries = Vec::new();
    let mut active_content_bytes = 0_usize;

    for (source_order, source) in sources.iter().enumerate() {
        if !seen_books.insert(source.lorebook_id) {
            skipped.push(SkippedLorebookSource {
                provenance: source.provenance,
                lorebook_id: source.lorebook_id,
                reason: LorebookSourceSkipReason::Duplicate,
            });
            continue;
        }
        let Some(details) = source.details.as_ref() else {
            skipped.push(SkippedLorebookSource {
                provenance: source.provenance,
                lorebook_id: source.lorebook_id,
                reason: LorebookSourceSkipReason::Missing,
            });
            continue;
        };
        if details.book.id != source.lorebook_id {
            return Err(MultiLorebookActivationError::Invalid(
                LorebookValidationError::WrongBook,
            ));
        }
        if details.book.status == LifecycleStatus::Archived {
            skipped.push(SkippedLorebookSource {
                provenance: source.provenance,
                lorebook_id: source.lorebook_id,
                reason: LorebookSourceSkipReason::Archived,
            });
            continue;
        }
        details.validate()?;
        let resolved = ResolvedLorebookSource {
            provenance: source.provenance,
            lorebook_id: source.lorebook_id,
            name: details.book.name.clone(),
            book_revision: details.book.revision,
            source_order,
        };
        let activation = matcher.activate(
            &details.book,
            &details.entries,
            recent_messages,
            latest_user_message,
        )?;
        for matched in activation.matches {
            active_content_bytes = active_content_bytes.saturating_add(matched.entry.content.len());
            if active_content_bytes > MAX_ACTIVE_LOREBOOK_CONTENT_BYTES {
                return Err(MultiLorebookActivationError::ActiveContentTooLarge);
            }
            active_entries.push((
                matched.entry.ordinal,
                matched.entry.created_at,
                source_order,
                ResolvedLorebookEntry {
                    entry: matched.entry,
                    source: resolved.clone(),
                    matched_keywords: matched.matched_keywords,
                    matched_secondary_keywords: matched.matched_secondary_keywords,
                    always_active: matched.always_active,
                },
            ));
        }
        resolved_sources.push(resolved);
    }

    active_entries.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    Ok(MultiLorebookActivation {
        entries: active_entries
            .into_iter()
            .map(|(_, _, _, entry)| entry)
            .collect(),
        sources: resolved_sources,
        skipped,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LorebookMutationResult {
    pub details: LorebookDetails,
    /// Explicitly repeated so callers can feed it to their next CAS even when
    /// they do not retain the nested book snapshot.
    pub book_revision: Revision,
}

/// A bounded lorebook library query. Adapters filter by status first, then use
/// the opaque keyset cursor and deterministic `updated_at DESC, id ASC` order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LorebookLibraryQuery {
    pub page: PageRequest,
    pub status: LifecycleFilter,
    /// Keeps the books whose name contains this text, ignoring ASCII case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_contains: Option<String>,
}

impl Default for LorebookLibraryQuery {
    fn default() -> Self {
        Self {
            page: PageRequest::default(),
            status: LifecycleFilter::Active,
            name_contains: None,
        }
    }
}

pub trait LorebookRepository: Send + Sync {
    fn create(
        &self,
        metadata: LorebookMetadataDraft,
        entries: Vec<LorebookEntryDraft>,
        now: TimestampMillis,
    ) -> Result<LorebookDetails, LorebookRepositoryError>;
    fn get(&self, id: LorebookId) -> Result<Option<LorebookDetails>, LorebookRepositoryError>;
    fn page(&self, query: LorebookLibraryQuery) -> Result<Page<Lorebook>, LorebookRepositoryError>;
    fn revise_metadata(
        &self,
        id: LorebookId,
        expected_revision: Revision,
        metadata: LorebookMetadataDraft,
        now: TimestampMillis,
    ) -> Result<LorebookMutationResult, LorebookRepositoryError>;
    fn mutate_entries(
        &self,
        book: LorebookId,
        expected_revision: Revision,
        mutation: LorebookEntryMutation,
        now: TimestampMillis,
    ) -> Result<LorebookMutationResult, LorebookRepositoryError>;
    /// Returns the complete post-archive aggregate and new book CAS revision.
    fn archive(
        &self,
        id: LorebookId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<LorebookMutationResult, LorebookRepositoryError>;
    fn restore(
        &self,
        id: LorebookId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<LorebookMutationResult, LorebookRepositoryError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum LorebookReference {
    Character {
        id: CharacterId,
    },
    Persona {
        id: PersonaId,
    },
    Group {
        id: GroupId,
    },
    Starter {
        character_id: CharacterId,
        starter_id: ConversationStarterId,
    },
}

pub trait LorebookDependencyReader: Send + Sync {
    fn references_to(
        &self,
        lorebook_id: LorebookId,
    ) -> Result<Vec<LorebookReference>, LorebookDependencyError>;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LorebookDependencyError {
    #[error("lorebook dependency failure: {0}")]
    Failure(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LorebookRepositoryError {
    #[error("lorebook validation failed: {0}")]
    Invalid(#[from] LorebookValidationError),
    #[error("lorebook repository conflict")]
    Conflict,
    #[error("lorebook not found")]
    NotFound,
    #[error("lorebook entry was not found")]
    EntryNotFound,
    #[error("lorebook repository failure: {0}")]
    Failure(String),
}

/// Convenience function for callers that do not need to retain a matcher.
pub fn activate_lorebook_entries(
    book: &Lorebook,
    entries: &[LorebookEntry],
    recent_messages: &[String],
    latest_user_message: Option<&str>,
    scan_depth: usize,
) -> Result<LorebookActivation, LorebookValidationError> {
    LorebookMatcher::new(scan_depth).activate(book, entries, recent_messages, latest_user_message)
}

pub fn preview_lorebook(
    book: &Lorebook,
    entries: &[LorebookEntry],
    recent_messages: &[String],
    latest_user_message: Option<&str>,
    scan_depth: usize,
) -> Result<LorebookPreview, LorebookValidationError> {
    LorebookMatcher::new(scan_depth).preview(book, entries, recent_messages, latest_user_message)
}

pub fn explain_lorebook(
    book: &Lorebook,
    entries: &[LorebookEntry],
    recent_messages: &[String],
    latest_user_message: Option<&str>,
    scan_depth: usize,
) -> Result<LorebookExplanation, LorebookValidationError> {
    LorebookMatcher::new(scan_depth).explain(book, entries, recent_messages, latest_user_message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEPTH: usize = 10;

    fn book(policy: DetectionPolicy) -> Lorebook {
        Lorebook {
            id: LorebookId::new(),
            status: LifecycleStatus::Active,
            name: "World".into(),
            detection_policy: policy,
            icon_asset_id: None,
            behavior_version: LorebookBehaviorVersion::LegacyV1,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::UNIX_EPOCH,
            updated_at: TimestampMillis::UNIX_EPOCH,
        }
    }

    fn entry(book: &Lorebook, ordinal: u32, keyword: &str) -> LorebookEntry {
        LorebookEntry {
            id: LorebookEntryId::new(),
            lorebook_id: book.id,
            title: "Entry".into(),
            enabled: true,
            always_active: false,
            keywords: vec![keyword.into()],
            secondary_keywords: Vec::new(),
            secondary_logic: SecondaryKeywordLogic::AndAny,
            case_sensitive: false,
            match_mode: KeywordMatchMode::Literal,
            content: "Lore".into(),
            priority: 100,
            ordinal,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(i64::from(ordinal)),
            updated_at: TimestampMillis::new(i64::from(ordinal)),
        }
    }

    fn snapshot_entry(ordinal: u32, keyword: &str) -> LorebookSnapshotActivationEntry {
        LorebookSnapshotActivationEntry {
            entry_id: LorebookEntryId::new(),
            title: "Entry".into(),
            enabled: true,
            always_active: false,
            keywords: vec![keyword.into()],
            secondary_keywords: Vec::new(),
            secondary_logic: SecondaryKeywordLogic::AndAny,
            case_sensitive: false,
            match_mode: KeywordMatchMode::Literal,
            content: "Lore".into(),
            priority: 100,
            ordinal,
        }
    }

    fn snapshot_source(
        lorebook_id: LorebookId,
        root_revision: Revision,
        source_order: usize,
        detection_policy: DetectionPolicy,
        entries: Vec<LorebookSnapshotActivationEntry>,
    ) -> LorebookSnapshotActivationSource {
        LorebookSnapshotActivationSource {
            lorebook_id,
            root_revision,
            source_order,
            detection_policy,
            behavior_version: LorebookBehaviorVersion::LegacyV1,
            entries,
        }
    }

    fn secondary_entry(
        logic: SecondaryKeywordLogic,
        secondary: &[&str],
    ) -> (Lorebook, LorebookEntry) {
        let book = book(DetectionPolicy::LatestUserMessage);
        let mut value = entry(&book, 0, "needle");
        value.secondary_keywords = secondary.iter().map(|keyword| (*keyword).into()).collect();
        value.secondary_logic = logic;
        (book, value)
    }

    fn fires(logic: SecondaryKeywordLogic, secondary: &[&str], message: &str) -> bool {
        let (book, entry) = secondary_entry(logic, secondary);
        let matcher = LorebookMatcher::new(DEPTH);
        let activated = !matcher
            .activate(&book, std::slice::from_ref(&entry), &[], Some(message))
            .expect("valid lorebook")
            .entries
            .is_empty();
        let explained = matcher
            .explain(&book, &[entry], &[], Some(message))
            .expect("valid lorebook")
            .entries[0]
            .active;
        assert_eq!(activated, explained);
        activated
    }

    #[test]
    fn secondary_logic_and_any_needs_one_secondary_match() {
        use SecondaryKeywordLogic::AndAny;
        assert!(fires(AndAny, &["red", "blue"], "needle and blue"));
        assert!(!fires(AndAny, &["red", "blue"], "needle only"));
        assert!(!fires(AndAny, &["red"], "red without the primary"));
    }

    #[test]
    fn secondary_logic_not_all_fails_only_when_every_secondary_matches() {
        use SecondaryKeywordLogic::NotAll;
        assert!(fires(NotAll, &["red", "blue"], "needle and red"));
        assert!(fires(NotAll, &["red", "blue"], "needle only"));
        assert!(!fires(NotAll, &["red", "blue"], "needle red blue"));
    }

    #[test]
    fn secondary_logic_not_any_fails_when_one_secondary_matches() {
        use SecondaryKeywordLogic::NotAny;
        assert!(fires(NotAny, &["red", "blue"], "needle only"));
        assert!(!fires(NotAny, &["red", "blue"], "needle and red"));
    }

    #[test]
    fn secondary_logic_and_all_needs_every_secondary_match() {
        use SecondaryKeywordLogic::AndAll;
        assert!(fires(AndAll, &["red", "blue"], "needle red blue"));
        assert!(!fires(AndAll, &["red", "blue"], "needle and red"));
        assert!(!fires(AndAll, &["red", "blue"], "needle only"));
    }

    #[test]
    fn empty_secondary_list_means_no_condition_for_every_logic() {
        for logic in [
            SecondaryKeywordLogic::AndAny,
            SecondaryKeywordLogic::NotAll,
            SecondaryKeywordLogic::NotAny,
            SecondaryKeywordLogic::AndAll,
        ] {
            assert!(fires(logic, &[], "needle"));
            assert!(fires(logic, &["  "], "needle"));
            assert!(!fires(logic, &[], "nothing"));
        }
    }

    #[test]
    fn secondary_keywords_use_the_entry_match_mode_and_case_rules() {
        let (book, mut value) = secondary_entry(SecondaryKeywordLogic::AndAny, &["re+d"]);
        value.match_mode = KeywordMatchMode::Regex;
        value.keywords = vec!["needle".into()];
        let activate = |value: &LorebookEntry, message: &str| {
            !LorebookMatcher::new(DEPTH)
                .activate(&book, std::slice::from_ref(value), &[], Some(message))
                .expect("valid lorebook")
                .entries
                .is_empty()
        };
        assert!(activate(&value, "needle\nreed"));
        value.secondary_keywords = vec!["RED".into()];
        value.match_mode = KeywordMatchMode::Literal;
        value.case_sensitive = true;
        assert!(!activate(&value, "needle red"));
        assert!(activate(&value, "needle RED"));
    }

    #[test]
    fn explain_reports_secondary_not_met_and_matched_secondary_keywords() {
        let (book, value) = secondary_entry(SecondaryKeywordLogic::NotAny, &["red", "blue"]);
        let explained = LorebookMatcher::new(DEPTH)
            .explain(
                &book,
                std::slice::from_ref(&value),
                &[],
                Some("needle and red"),
            )
            .expect("valid lorebook");
        assert_eq!(explained.entries[0].reason, "secondary_not_met");
        assert!(!explained.entries[0].active);
        assert_eq!(explained.entries[0].matched_keywords, vec!["needle"]);
        assert_eq!(explained.entries[0].matched_secondary_keywords, vec!["red"]);

        let explained = LorebookMatcher::new(DEPTH)
            .explain(&book, &[value], &[], Some("needle"))
            .expect("valid lorebook");
        assert_eq!(explained.entries[0].reason, "keyword_match");
        assert!(explained.entries[0].matched_secondary_keywords.is_empty());
    }

    #[test]
    fn always_active_entries_ignore_secondary_keywords() {
        let (book, mut value) = secondary_entry(SecondaryKeywordLogic::AndAll, &["red"]);
        value.always_active = true;
        let activated = LorebookMatcher::new(DEPTH)
            .activate(&book, &[value], &[], Some("nothing"))
            .expect("valid lorebook");
        assert_eq!(activated.entries.len(), 1);
    }

    #[test]
    fn snapshot_activation_applies_secondary_logic() {
        let mut gated = snapshot_entry(0, "needle");
        gated.secondary_keywords = vec!["red".into()];
        gated.secondary_logic = SecondaryKeywordLogic::AndAll;
        let source = snapshot_source(
            LorebookId::new(),
            Revision::INITIAL,
            0,
            DetectionPolicy::LatestUserMessage,
            vec![gated.clone()],
        );
        let blocked = resolve_lorebook_snapshot_activation(
            std::slice::from_ref(&source),
            &[],
            Some("needle"),
            DEPTH,
        )
        .expect("valid snapshot source");
        assert!(blocked.entries.is_empty());
        let allowed =
            resolve_lorebook_snapshot_activation(&[source], &[], Some("needle red"), DEPTH)
                .expect("valid snapshot source");
        assert_eq!(allowed.activated_entry_ids, vec![gated.entry_id]);
    }

    #[test]
    fn secondary_keywords_validate_like_primary_keywords() {
        let (book, mut value) = secondary_entry(SecondaryKeywordLogic::AndAny, &["["]);
        assert!(value.validate().is_ok());
        value.match_mode = KeywordMatchMode::Regex;
        assert!(matches!(
            LorebookMatcher::new(DEPTH).activate(&book, &[value.clone()], &[], None),
            Err(LorebookValidationError::InvalidRegex(_))
        ));
        value.match_mode = KeywordMatchMode::Literal;
        value.secondary_keywords = vec!["k".repeat(MAX_PROSE_BYTES + 1)];
        assert_eq!(
            value.validate(),
            Err(LorebookValidationError::KeywordTooLarge)
        );
    }

    #[test]
    fn entry_json_without_secondary_fields_reads_as_no_condition() {
        let book = book(DetectionPolicy::LatestUserMessage);
        let mut value = serde_json::to_value(LorebookEntryDraft::from(entry(&book, 0, "needle")))
            .expect("draft value");
        let object = value.as_object_mut().expect("draft object");
        object.remove("secondary_keywords");
        object.remove("secondary_logic");
        let draft = serde_json::from_value::<LorebookEntryDraft>(value).expect("legacy draft");
        assert!(draft.secondary_keywords.is_empty());
        assert_eq!(draft.secondary_logic, SecondaryKeywordLogic::AndAny);
    }

    #[test]
    fn legacy_literal_matching_preserves_boundaries_and_scripts() {
        assert!(!keyword_matches("art", "party", false).expect("bounded match"));
        assert!(keyword_matches("art", "made art", false).expect("bounded match"));
        assert!(keyword_matches("dragon*", "dragonstone", false).expect("bounded match"));
        assert!(keyword_matches("東京", "今日は東京へ行く", false).expect("bounded match"));
        assert!(keyword_matches("กรุงเทพ", "ฉันอยู่กรุงเทพมหานคร", false).expect("bounded match"));
        assert!(
            keyword_matches_with_mode("東京|大阪", "大阪", false, KeywordMatchMode::Regex)
                .expect("bounded regex")
        );
    }

    #[test]
    fn recent_window_uses_latest_ten_and_priority_is_metadata() {
        let book = book(DetectionPolicy::RecentMessageWindow);
        let mut entries = vec![entry(&book, 0, "needle"), entry(&book, 1, "other")];
        entries[0].priority = 10_000;
        let mut messages = (0..11).map(|n| format!("message {n}")).collect::<Vec<_>>();
        messages[0] = "needle".into();
        assert!(
            LorebookMatcher::new(DEPTH)
                .activate(&book, &entries, &messages, None)
                .expect("valid lorebook")
                .entries
                .is_empty()
        );
        messages[1] = "needle".into();
        let activated = LorebookMatcher::new(DEPTH)
            .activate(&book, &entries, &messages, None)
            .expect("valid lorebook");
        assert_eq!(activated.entries.len(), 1);
        assert_eq!(activated.entries[0].ordinal, 0);
    }

    #[test]
    fn scan_depth_bounds_the_recent_window_and_leaves_latest_user_alone() {
        let recent = book(DetectionPolicy::RecentMessageWindow);
        let entries = vec![entry(&recent, 0, "needle")];
        let mut messages = (0..25).map(|n| format!("message {n}")).collect::<Vec<_>>();
        let active = |depth: usize, messages: &[String]| {
            !LorebookMatcher::new(depth)
                .activate(&recent, &entries, messages, None)
                .expect("valid lorebook")
                .entries
                .is_empty()
        };
        messages[21] = "needle".into();
        assert!(!active(3, &messages));
        assert!(active(10, &messages));
        messages[21] = "message 21".into();
        messages[22] = "needle".into();
        assert!(active(3, &messages));
        assert!(!active(1, &messages));
        messages[22] = "message 22".into();
        messages[5] = "needle".into();
        assert!(active(20, &messages));
        assert!(!active(19, &messages));
        assert!(!active(10, &messages));

        let latest = book(DetectionPolicy::LatestUserMessage);
        let latest_entries = vec![entry(&latest, 0, "needle")];
        for depth in [1, 3, 20] {
            assert!(
                LorebookMatcher::new(depth)
                    .activate(&latest, &latest_entries, &messages, Some("no match"))
                    .expect("valid lorebook")
                    .entries
                    .is_empty()
            );
        }
    }

    #[test]
    fn always_active_and_latest_user_work() {
        let book = book(DetectionPolicy::LatestUserMessage);
        let mut active = entry(&book, 0, "");
        active.always_active = true;
        let matched = entry(&book, 1, "needle");
        let result = LorebookMatcher::new(DEPTH)
            .activate(&book, &[active, matched], &["no".into()], Some("needle"))
            .expect("valid lorebook");
        assert_eq!(result.entries.len(), 2);
    }

    #[test]
    fn snapshot_activation_preserves_recent_ten_and_latest_user_detection() {
        let recent_id = LorebookId::new();
        let latest_id = LorebookId::new();
        let recent_entry = snapshot_entry(0, "needle");
        let latest_entry = snapshot_entry(0, "needle");
        let sources = vec![
            snapshot_source(
                recent_id,
                Revision::new(7),
                0,
                DetectionPolicy::RecentMessageWindow,
                vec![recent_entry.clone()],
            ),
            snapshot_source(
                latest_id,
                Revision::new(8),
                1,
                DetectionPolicy::LatestUserMessage,
                vec![latest_entry.clone()],
            ),
        ];
        let mut messages = (0..11).map(|n| format!("message {n}")).collect::<Vec<_>>();
        messages[0] = "needle".into();
        let result =
            resolve_lorebook_snapshot_activation(&sources, &messages, Some("other"), DEPTH)
                .expect("valid snapshot sources");
        assert!(result.entries.is_empty());

        messages[1] = "needle".into();
        let result =
            resolve_lorebook_snapshot_activation(&sources, &messages, Some("other"), DEPTH)
                .expect("valid snapshot sources");
        assert_eq!(result.activated_lorebook_ids, vec![recent_id]);
        assert_eq!(result.activated_entry_ids, vec![recent_entry.entry_id]);

        let result = resolve_lorebook_snapshot_activation(&sources, &[], Some("needle"), DEPTH)
            .expect("valid snapshot sources");
        assert_eq!(
            result.activated_lorebook_ids,
            vec![latest_id],
            "latest-user detection does not inspect recent-message context"
        );
        assert_eq!(result.activated_entry_ids, vec![latest_entry.entry_id]);
    }

    #[test]
    fn snapshot_activation_keeps_always_active_and_skips_disabled_entries() {
        let lorebook_id = LorebookId::new();
        let mut always_active = snapshot_entry(0, "");
        always_active.always_active = true;
        let mut disabled = snapshot_entry(1, "needle");
        disabled.enabled = false;
        let ordinary = snapshot_entry(2, "needle");
        let result = resolve_lorebook_snapshot_activation(
            &[snapshot_source(
                lorebook_id,
                Revision::INITIAL,
                0,
                DetectionPolicy::LatestUserMessage,
                vec![always_active.clone(), disabled, ordinary.clone()],
            )],
            &[],
            Some("needle"),
            DEPTH,
        )
        .expect("valid snapshot source");
        assert_eq!(result.activated_lorebook_ids, vec![lorebook_id]);
        assert_eq!(
            result.activated_entry_ids,
            vec![always_active.entry_id, ordinary.entry_id]
        );
    }

    #[test]
    fn snapshot_activation_deduplicates_books_and_orders_by_source_then_ordinal() {
        let first_id = LorebookId::new();
        let second_id = LorebookId::new();
        let first_entry = snapshot_entry(0, "needle");
        let mut second_entry = snapshot_entry(0, "needle");
        second_entry.content = "Second".into();
        let duplicate_entry = snapshot_entry(0, "needle");
        let sources = vec![
            snapshot_source(
                first_id,
                Revision::new(11),
                9,
                DetectionPolicy::LatestUserMessage,
                vec![first_entry.clone()],
            ),
            snapshot_source(
                second_id,
                Revision::new(12),
                2,
                DetectionPolicy::LatestUserMessage,
                vec![second_entry.clone()],
            ),
            snapshot_source(
                first_id,
                Revision::new(99),
                0,
                DetectionPolicy::LatestUserMessage,
                vec![duplicate_entry],
            ),
        ];
        let result = resolve_lorebook_snapshot_activation(&sources, &[], Some("needle"), DEPTH)
            .expect("valid snapshot sources");
        assert_eq!(result.sources.len(), 2);
        assert_eq!(
            result.entries[0].source.root_revision,
            Revision::new(12),
            "the first source is ordered by its supplied binding order"
        );
        assert_eq!(
            result.activated_lorebook_ids,
            vec![second_id, first_id],
            "duplicate book IDs do not contribute a second activation"
        );
        assert_eq!(
            result.activated_entry_ids,
            vec![second_entry.entry_id, first_entry.entry_id]
        );
    }

    #[test]
    fn snapshot_activation_has_no_entry_count_bound_but_enforces_content_bound() {
        let first_id = LorebookId::new();
        let second_id = LorebookId::new();
        let first_entries = (0..10_001)
            .map(|ordinal| snapshot_entry(ordinal as u32, "needle"))
            .collect::<Vec<_>>();
        let second_entries = (0..10_001)
            .map(|ordinal| snapshot_entry(ordinal as u32, "needle"))
            .collect::<Vec<_>>();
        let result = resolve_lorebook_snapshot_activation(
            &[
                snapshot_source(
                    first_id,
                    Revision::INITIAL,
                    0,
                    DetectionPolicy::LatestUserMessage,
                    first_entries,
                ),
                snapshot_source(
                    second_id,
                    Revision::INITIAL,
                    1,
                    DetectionPolicy::LatestUserMessage,
                    second_entries,
                ),
            ],
            &[],
            Some("needle"),
            DEPTH,
        )
        .expect("legacy had no active entry count limit");
        assert_eq!(result.entries.len(), 20_002);

        let oversized = (0..5)
            .map(|ordinal| {
                let mut entry = snapshot_entry(ordinal, "");
                entry.always_active = true;
                entry.content = "x".repeat(MAX_ACTIVE_LOREBOOK_CONTENT_BYTES / 4 + 1);
                entry
            })
            .collect::<Vec<_>>();
        let result = resolve_lorebook_snapshot_activation(
            &[snapshot_source(
                LorebookId::new(),
                Revision::INITIAL,
                0,
                DetectionPolicy::LatestUserMessage,
                oversized,
            )],
            &[],
            None,
            DEPTH,
        );
        assert_eq!(
            result,
            Err(MultiLorebookActivationError::ActiveContentTooLarge)
        );
    }

    #[test]
    fn invalid_regex_and_order_are_rejected() {
        let book = book(DetectionPolicy::RecentMessageWindow);
        let mut bad = entry(&book, 0, "[");
        bad.match_mode = KeywordMatchMode::Regex;
        assert!(matches!(
            LorebookMatcher::new(DEPTH).activate(&book, &[bad], &[], None),
            Err(LorebookValidationError::InvalidRegex(_))
        ));
        let bad_order = entry(&book, 4, "x");
        assert_eq!(
            LorebookMatcher::new(DEPTH).activate(&book, &[bad_order], &[], None),
            Err(LorebookValidationError::InvalidOrdering)
        );
    }

    #[test]
    fn case_insensitive_regex_preserves_escape_classes_and_validation() {
        for (pattern, matching, nonmatching) in [
            (r"^\S+$", "HERO", " "),
            (r"^\W+$", "!", "HERO"),
            (r"^\D+$", "HERO", "123"),
            (r"a\Bb", "ab", "a b"),
            (r"(?P<HERO>hero)", "HERO", "villain"),
        ] {
            validate_regex_keyword(pattern, false).expect("original pattern compiles");
            assert!(
                keyword_matches_with_mode(pattern, matching, false, KeywordMatchMode::Regex)
                    .expect("valid pattern"),
                "{pattern}"
            );
            assert!(
                !keyword_matches_with_mode(pattern, nonmatching, false, KeywordMatchMode::Regex)
                    .expect("valid pattern"),
                "{pattern}"
            );
        }
        assert!(validate_regex_keyword(r"hero\Z", false).is_err());
    }

    #[test]
    fn regex_keywords_validate_in_the_form_the_matcher_compiles() {
        assert!(validate_regex_keyword(r"hero\Z", false).is_err());
        assert!(validate_regex_keyword(r"hero\Z", true).is_err());
        assert!(validate_regex_keyword(r"\w{100}", false).is_ok());
        assert!(validate_regex_keyword("[", false).is_err());
        let book = book(DetectionPolicy::LatestUserMessage);
        let mut upper = entry(&book, 0, r"HERO\z");
        upper.match_mode = KeywordMatchMode::Regex;
        assert!(upper.validate().is_ok());
        assert_eq!(
            LorebookMatcher::new(DEPTH)
                .activate(&book, &[upper], &[], Some("the hero"))
                .expect("valid lorebook")
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn preview_and_explanation_are_pure() {
        let book = book(DetectionPolicy::LatestUserMessage);
        let entry = entry(&book, 0, "needle");
        let preview = LorebookMatcher::new(DEPTH)
            .preview(&book, &[entry], &[], Some("needle"))
            .expect("valid lorebook preview");
        assert_eq!(preview.content, "Lore");
        assert_eq!(
            preview.activation.matches[0].matched_keywords,
            vec!["needle"]
        );
    }

    #[test]
    fn legacy_recent_window_is_fixed_at_ten_messages() {
        let book = book(DetectionPolicy::RecentMessageWindow);
        let entries = vec![entry(&book, 0, "needle")];
        let mut messages = (0..11)
            .map(|index| format!("message {index}"))
            .collect::<Vec<_>>();
        messages[0] = "needle".into();
        assert!(
            LorebookMatcher::new(DEPTH)
                .activate(&book, &entries, &messages, None)
                .expect("valid lorebook")
                .entries
                .is_empty()
        );
    }

    #[test]
    fn lorebook_does_not_limit_context_bytes_or_keyword_and_entry_counts() {
        let book = book(DetectionPolicy::LatestUserMessage);
        let literal = entry(&book, 0, "x");
        let mut regex = literal.clone();
        regex.match_mode = KeywordMatchMode::Regex;
        regex.keywords = (0..20_000).map(|_| "x".to_owned()).collect();
        assert_eq!(validate_entries(book.id, &[regex]), Ok(()));
        let mut message = "y".repeat(2 * 1024 * 1024);
        message.push_str(" x");
        let entries = vec![literal];
        assert_eq!(
            LorebookMatcher::new(DEPTH)
                .activate(&book, &entries, &[], Some(&message))
                .expect("context over 1 MiB")
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn lorebook_and_entry_reject_reversed_timestamps() {
        let mut value = book(DetectionPolicy::LatestUserMessage);
        value.created_at = TimestampMillis::new(2);
        value.updated_at = TimestampMillis::new(1);
        assert_eq!(
            value.validate(),
            Err(LorebookValidationError::InvalidTimestampOrder)
        );
        let valid_book = book(DetectionPolicy::LatestUserMessage);
        let mut value = entry(&valid_book, 0, "needle");
        value.created_at = TimestampMillis::new(2);
        value.updated_at = TimestampMillis::new(1);
        assert_eq!(
            value.validate(),
            Err(LorebookValidationError::InvalidTimestampOrder)
        );
    }

    #[test]
    fn entry_drafts_are_closed_and_replace_preserves_limits() {
        let book = book(DetectionPolicy::LatestUserMessage);
        let authored = LorebookEntryDraft::from(entry(&book, 0, "needle"));
        let mut value = serde_json::to_value(&authored).expect("draft value");
        value["id"] = serde_json::json!(LorebookEntryId::new());
        assert!(serde_json::from_value::<LorebookEntryDraft>(value).is_err());
        let provenance = LorebookSourceProvenance::Starter {
            character_id: CharacterId::new(),
            starter_id: ConversationStarterId::new(),
        };
        let mut encoded = serde_json::to_value(provenance).expect("provenance value");
        encoded["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<LorebookSourceProvenance>(encoded).is_err());
        assert!(
            LorebookEntryMutation::Replace {
                drafts: vec![authored.clone()]
            }
            .validate()
            .is_ok()
        );
        assert_eq!(
            LorebookEntryMutation::Replace {
                drafts: vec![authored; 10_001]
            }
            .validate(),
            Ok(())
        );
    }

    #[test]
    fn blank_entries_and_long_world_info_titles_and_keywords_are_valid_like_legacy() {
        let book = book(DetectionPolicy::LatestUserMessage);
        let mut blank = entry(&book, 0, "needle");
        blank.title = String::new();
        blank.content = String::new();
        blank.keywords = Vec::new();
        assert!(blank.validate().is_ok());
        blank.title = "t".repeat(4096);
        blank.keywords = vec!["k".repeat(4096)];
        assert!(blank.validate().is_ok());
        blank.title = "x".repeat(MAX_PROSE_BYTES + 1);
        assert!(blank.validate().is_err());
    }

    #[test]
    fn multi_book_resolution_skips_archived_missing_and_duplicates() {
        let first = book(DetectionPolicy::LatestUserMessage);
        let second = book(DetectionPolicy::LatestUserMessage);
        let mut archived = book(DetectionPolicy::LatestUserMessage);
        archived.status = LifecycleStatus::Archived;
        let first_entry = entry(&first, 0, "needle");
        let mut second_entry = entry(&second, 0, "needle");
        second_entry.created_at = TimestampMillis::new(-1);
        let sources = vec![
            LorebookActivationSource {
                provenance: LorebookSourceProvenance::Character {
                    id: CharacterId::new(),
                },
                lorebook_id: first.id,
                details: Some(LorebookDetails {
                    book: first.clone(),
                    entries: vec![first_entry],
                }),
            },
            LorebookActivationSource {
                provenance: LorebookSourceProvenance::Group { id: GroupId::new() },
                lorebook_id: second.id,
                details: Some(LorebookDetails {
                    book: second.clone(),
                    entries: vec![second_entry],
                }),
            },
            LorebookActivationSource {
                provenance: LorebookSourceProvenance::Persona {
                    id: PersonaId::new(),
                },
                lorebook_id: archived.id,
                details: Some(LorebookDetails {
                    book: archived,
                    entries: vec![],
                }),
            },
            LorebookActivationSource {
                provenance: LorebookSourceProvenance::Starter {
                    character_id: CharacterId::new(),
                    starter_id: ConversationStarterId::new(),
                },
                lorebook_id: LorebookId::new(),
                details: None,
            },
            LorebookActivationSource {
                provenance: LorebookSourceProvenance::Group { id: GroupId::new() },
                lorebook_id: first.id,
                details: None,
            },
        ];
        let resolved = resolve_lorebook_activation(&sources, &[], Some("needle"), DEPTH)
            .expect("all supplied active books are valid");
        assert_eq!(resolved.sources.len(), 2);
        assert_eq!(resolved.entries.len(), 2);
        assert_eq!(resolved.entries[0].source.source_order, 1);
        assert_eq!(resolved.entries[1].source.source_order, 0);
        assert_eq!(resolved.entries[0].source.book_revision, second.revision);
        assert_eq!(
            resolved
                .skipped
                .iter()
                .map(|item| item.reason)
                .collect::<Vec<_>>(),
            vec![
                LorebookSourceSkipReason::Archived,
                LorebookSourceSkipReason::Missing,
                LorebookSourceSkipReason::Duplicate
            ]
        );
    }

    #[test]
    fn multi_book_resolution_has_no_active_entry_or_source_count_bound() {
        let first_book = book(DetectionPolicy::LatestUserMessage);
        let entries = (0..10_001)
            .map(|ordinal| entry(&first_book, ordinal as u32, "needle"))
            .collect::<Vec<_>>();
        let details = LorebookDetails {
            book: first_book.clone(),
            entries,
        };
        let second = book(DetectionPolicy::LatestUserMessage);
        let second_details = LorebookDetails {
            book: second.clone(),
            entries: (0..10_001)
                .map(|ordinal| entry(&second, ordinal as u32, "needle"))
                .collect(),
        };
        let many_sources = (0..200)
            .map(|_| {
                let book = book(DetectionPolicy::LatestUserMessage);
                LorebookActivationSource {
                    provenance: LorebookSourceProvenance::Group { id: GroupId::new() },
                    lorebook_id: book.id,
                    details: Some(LorebookDetails {
                        entries: vec![entry(&book, 0, "needle")],
                        book,
                    }),
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            resolve_lorebook_activation(&many_sources, &[], Some("needle"), DEPTH)
                .expect("legacy had no active lorebook limit")
                .entries
                .len(),
            200
        );
        assert_eq!(
            resolve_lorebook_activation(
                &[
                    LorebookActivationSource {
                        provenance: LorebookSourceProvenance::Character {
                            id: CharacterId::new()
                        },
                        lorebook_id: first_book.id,
                        details: Some(details),
                    },
                    LorebookActivationSource {
                        provenance: LorebookSourceProvenance::Group { id: GroupId::new() },
                        lorebook_id: second.id,
                        details: Some(second_details),
                    }
                ],
                &[],
                Some("needle"),
                DEPTH,
            )
            .expect("legacy had no active entry limit")
            .entries
            .len(),
            20_002
        );
    }

    #[test]
    fn multi_book_resolution_enforces_active_content_bound() {
        let value = "x".repeat(crate::MAX_PROSE_BYTES);
        let make_book = || book(DetectionPolicy::LatestUserMessage);
        let mut sources = Vec::new();
        for _ in 0..5 {
            let current = make_book();
            let mut current_entry = entry(&current, 0, "");
            current_entry.always_active = true;
            current_entry.content = value.clone();
            sources.push(LorebookActivationSource {
                provenance: LorebookSourceProvenance::Character {
                    id: CharacterId::new(),
                },
                lorebook_id: current.id,
                details: Some(LorebookDetails {
                    book: current,
                    entries: vec![current_entry],
                }),
            });
        }
        assert_eq!(
            resolve_lorebook_activation(&sources, &[], None, DEPTH),
            Err(MultiLorebookActivationError::ActiveContentTooLarge)
        );
    }

    #[test]
    fn lorebook_library_query_is_bounded_and_closed() {
        let query = LorebookLibraryQuery::default();
        assert_eq!(query.status, LifecycleFilter::Active);
        assert_eq!(query.page.limit.get(), 50);
        let mut encoded = serde_json::to_value(&query).expect("query value");
        encoded["listAll"] = serde_json::json!(true);
        assert!(serde_json::from_value::<LorebookLibraryQuery>(encoded).is_err());
    }
}
