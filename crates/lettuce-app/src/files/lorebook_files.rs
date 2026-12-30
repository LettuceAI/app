use lettuce_context::{
    DetectionPolicy, KeywordMatchMode, LorebookBehaviorVersion, LorebookDetails,
    LorebookEntryDraft, LorebookMetadataDraft, LorebookRepository, LorebookRepositoryError,
};
use lettuce_transfer::{
    LorebookTransfer, LorebookTransferEntry, LorebookTransferError, PackagedKeywordDetectionMode,
    PackagedKeywordMatchMode,
};
use lettuce_types::{LorebookId, TimestampMillis};

#[derive(Debug, thiserror::Error)]
pub enum LorebookFileError {
    #[error(transparent)]
    Format(#[from] LorebookTransferError),
    #[error("lorebook storage failed: {0}")]
    Repository(#[from] LorebookRepositoryError),
    #[error("Lorebook not found for export")]
    NotFound,
}

/// Lorebooks read from and written to World Info and USC files.
#[derive(Debug)]
pub struct LorebookFileCoordinator<'a, R: ?Sized> {
    repository: &'a R,
}

impl<'a, R: ?Sized> LorebookFileCoordinator<'a, R> {
    #[must_use]
    pub const fn new(repository: &'a R) -> Self {
        Self { repository }
    }
}

impl<R: LorebookRepository + ?Sized> LorebookFileCoordinator<'_, R> {
    /// A new lorebook from a World Info file.
    pub fn import_world_info(
        &self,
        json: &str,
        now: TimestampMillis,
    ) -> Result<LorebookDetails, LorebookFileError> {
        let (metadata, entries) = prepare_import(json, None)?;
        Ok(self.repository.create(metadata, entries, now)?)
    }

    pub fn export_world_info(&self, id: LorebookId) -> Result<String, LorebookFileError> {
        Ok(lettuce_transfer::export_world_info(&self.transfer(id)?)?)
    }

    fn transfer(&self, id: LorebookId) -> Result<LorebookTransfer, LorebookFileError> {
        let details = self
            .repository
            .get(id)?
            .ok_or(LorebookFileError::NotFound)?;
        Ok(lorebook_transfer(&details))
    }
}

pub(crate) fn prepare_import(
    json: &str,
    file_stem: Option<&str>,
) -> Result<(LorebookMetadataDraft, Vec<LorebookEntryDraft>), LorebookFileError> {
    let imported = lettuce_transfer::parse_lorebook_import(json, file_stem)?;
    Ok((
        LorebookMetadataDraft {
            name: imported.name,
            detection_policy: detection_policy(imported.keyword_detection_mode),
            icon_asset_id: None,
            behavior_version: LorebookBehaviorVersion::LegacyV1,
        },
        imported
            .entries
            .into_iter()
            .map(|entry| LorebookEntryDraft {
                title: entry.title,
                enabled: entry.enabled,
                always_active: entry.always_active,
                keywords: entry.keywords,
                secondary_keywords: entry.secondary_keywords,
                secondary_logic: entry.secondary_logic,
                case_sensitive: entry.case_sensitive,
                match_mode: match entry.keyword_match_mode {
                    lettuce_transfer::PackagedKeywordMatchMode::Literal => {
                        KeywordMatchMode::Literal
                    }
                    lettuce_transfer::PackagedKeywordMatchMode::Regex => KeywordMatchMode::Regex,
                },
                content: entry.content,
                priority: entry.priority,
            })
            .collect(),
    ))
}

pub(crate) fn lorebook_transfer(details: &LorebookDetails) -> LorebookTransfer {
    let mut entries = details.entries.clone();
    entries.sort_by_key(|entry| entry.ordinal);
    LorebookTransfer {
        id: details.book.id.to_string(),
        name: details.book.name.clone(),
        keyword_detection_mode: match details.book.detection_policy {
            DetectionPolicy::RecentMessageWindow => {
                PackagedKeywordDetectionMode::RecentMessageWindow
            }
            DetectionPolicy::LatestUserMessage => PackagedKeywordDetectionMode::LatestUserMessage,
        },
        entries: entries
            .into_iter()
            .map(|entry| LorebookTransferEntry {
                id: entry.id.to_string(),
                title: entry.title,
                enabled: entry.enabled,
                always_active: entry.always_active,
                keywords: entry.keywords,
                secondary_keywords: entry.secondary_keywords,
                secondary_logic: entry.secondary_logic,
                case_sensitive: entry.case_sensitive,
                keyword_match_mode: match entry.match_mode {
                    KeywordMatchMode::Literal => PackagedKeywordMatchMode::Literal,
                    KeywordMatchMode::Regex => PackagedKeywordMatchMode::Regex,
                },
                content: entry.content,
                priority: entry.priority,
                display_order: i32::try_from(entry.ordinal).unwrap_or(i32::MAX),
                created_at: entry.created_at.get(),
                updated_at: entry.updated_at.get(),
            })
            .collect(),
        created_at: details.book.created_at.get(),
        updated_at: details.book.updated_at.get(),
    }
}

const fn detection_policy(mode: PackagedKeywordDetectionMode) -> DetectionPolicy {
    match mode {
        PackagedKeywordDetectionMode::RecentMessageWindow => DetectionPolicy::RecentMessageWindow,
        PackagedKeywordDetectionMode::LatestUserMessage => DetectionPolicy::LatestUserMessage,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_usc_lorebook_import_keeps_every_entry_field() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let value = serde_json::json!({
            "schema": {"name": "USC", "version": "1.0"}, "kind": "lorebook",
            "payload": {"id": "old-book", "name": "Harbour", "keywordDetectionMode": "latestUserMessage",
                "createdAt": 10, "updatedAt": 20,
                "entries": [{"id": "old-entry", "title": " A title ", "enabled": false,
                    "alwaysActive": true, "keywords": [" Ship ", "sea"], "caseSensitive": true,
                    "content": "", "priority": -7, "displayOrder": 0, "createdAt": 11, "updatedAt": 12}]}
        });
        let imported = backend
            .lorebook_files()
            .import_world_info(&value.to_string(), TimestampMillis::new(30))
            .expect("USC import");
        assert_eq!(imported.book.name, "Harbour");
        assert_eq!(
            imported.book.detection_policy,
            DetectionPolicy::LatestUserMessage
        );
        assert_eq!(imported.entries.len(), 1);
        let entry = &imported.entries[0];
        assert_eq!(entry.title, " A title ");
        assert!(!entry.enabled && entry.always_active && entry.case_sensitive);
        assert_eq!(entry.keywords, [" Ship ", "sea"]);
        assert_eq!(entry.content, "");
        assert_eq!(entry.priority, -7);
        assert_eq!(entry.match_mode, KeywordMatchMode::Literal);
        assert_eq!(entry.created_at, TimestampMillis::new(30));
    }

    #[test]
    fn world_info_secondary_keywords_import_with_their_logic() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let imported = backend
            .lorebook_files()
            .import_world_info(
                &serde_json::json!({
                    "name": "Harbour",
                    "entries": {"0": {"keys": ["ship"], "keysecondary": ["sea", "storm"],
                        "selective": true, "selectiveLogic": 3, "content": "A ship"}}
                })
                .to_string(),
                TimestampMillis::new(30),
            )
            .expect("World Info import");
        let entry = &imported.entries[0];
        assert_eq!(entry.keywords, ["ship"]);
        assert_eq!(entry.secondary_keywords, ["sea", "storm"]);
        assert_eq!(
            entry.secondary_logic,
            lettuce_context::SecondaryKeywordLogic::AndAll
        );
    }

    #[test]
    fn world_info_with_long_keywords_and_titles_imports_like_legacy() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let files = backend.lorebook_files();
        let long_key = format!("({})", "sword|".repeat(400));
        let long_name = "Chronicle ".repeat(40);
        let imported = files
            .import_world_info(
                &serde_json::json!({
                    "name": "Epic",
                    "entries": {
                        "0": {"keys": [long_key], "content": "A long regex-like key"},
                        "1": {"name": long_name, "keys": ["short"], "content": "A long title"}
                    }
                })
                .to_string(),
                TimestampMillis::new(10),
            )
            .expect("long world info keys and titles import");
        assert_eq!(imported.entries.len(), 2);
        assert_eq!(imported.entries[0].keywords, vec![long_key.clone()]);
        assert_eq!(imported.entries[0].title, long_key);
        assert_eq!(imported.entries[1].title, long_name.trim());
    }

    #[test]
    fn a_world_info_file_round_trips_through_a_new_lorebook() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let files = backend.lorebook_files();
        let imported = files
            .import_world_info(
                &serde_json::json!({
                    "name": "Harbour",
                    "extensions": {"lettuceai": {"keywordDetectionMode": "latestUserMessage"}},
                    "entries": {
                        "2": {"keys": ["ship"], "content": "A ship", "insertion_order": 1, "priority": 3},
                        "1": {"name": "Key", "keys": ["key"], "content": "Ada keeps it", "insertion_order": 0, "disable": true}
                    }
                })
                .to_string(),
                TimestampMillis::new(10),
            )
            .expect("import");
        assert_eq!(imported.book.name, "Harbour");
        assert_eq!(
            imported.book.detection_policy,
            DetectionPolicy::LatestUserMessage
        );
        let exported: serde_json::Value = serde_json::from_str(
            &files
                .export_world_info(imported.book.id)
                .expect("world info"),
        )
        .expect("json");
        assert_eq!(exported["entries"]["1"]["name"], "Key");
        assert_eq!(exported["entries"]["1"]["enabled"], false);
        assert_eq!(exported["entries"]["2"]["priority"], 3);
        assert!(matches!(
            files.export_world_info(LorebookId::new()),
            Err(LorebookFileError::NotFound)
        ));
    }
}
