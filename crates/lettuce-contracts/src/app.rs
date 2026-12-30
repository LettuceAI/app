use serde::{Deserialize, Serialize};

/// This install's UI state (onboarding progress, dismissed hints, the last
/// route): JSON the frontend owns, stored on this device only.
pub type UiState = serde_json::Map<String, serde_json::Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum BuildVariant {
    Normal,
    Cuda,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum AppPlatform {
    Windows,
    Macos,
    Linux,
    Android,
    Ios,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppStatus {
    pub version: String,
    pub build_variant: BuildVariant,
    pub platform: AppPlatform,
    #[cfg_attr(
        feature = "specta",
        specta(type = std::collections::HashMap<String, specta_typescript::Unknown>)
    )]
    pub ui_state: UiState,
    /// A database from the previous app version was found on this device.
    pub legacy_database_detected: bool,
    pub legacy_state: LegacyState,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub unresolved_sync_conflicts: u64,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub purge_notices: u64,
    pub analytics_available: bool,
}

/// Which releases this build follows: dev builds only see dev builds and
/// stable builds only see stable releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    Stable,
    Dev,
}

/// The installer of a newer release that this app can download itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUpdateInstaller {
    pub filename: String,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub size_bytes: u64,
    /// The file is already downloaded and can be opened.
    pub downloaded: bool,
}

/// A newer release on this build's channel. Without an installer the
/// release page is the way to get it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUpdate {
    pub version: String,
    pub tag: String,
    pub release_url: String,
    pub installer: Option<AppUpdateInstaller>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUpdateCheck {
    pub current_version: String,
    pub channel: UpdateChannel,
    pub update: Option<AppUpdate>,
}

/// A release, by its tag, whose installer to download or open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUpdateRequest {
    pub tag: String,
}

/// Keys to set; a `null` value removes the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUiStateUpdateRequest {
    #[cfg_attr(
        feature = "specta",
        specta(type = std::collections::HashMap<String, specta_typescript::Unknown>)
    )]
    pub patch: UiState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUiStateView {
    #[cfg_attr(
        feature = "specta",
        specta(type = std::collections::HashMap<String, specta_typescript::Unknown>)
    )]
    pub state: UiState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum PurgeNoticeEntityDto {
    Conversation,
    Character,
    Group,
    DatabaseFile,
    MediaAsset,
    SyncEntity,
    UsageRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum PurgeNoticeReasonDto {
    KeptUnsentLocalChanges,
    RejournalIncomplete,
    RejournalDropped,
    DroppedAfterFailures,
    GroupBelowTwoMembers,
    MediaCollectionSkipped,
    NotSynced,
    ConflictCarried,
    UsageRecordUnreadable,
    UsageCostCaptureSkipped,
}

/// A delete that needs the user's attention; `entity_id` names the entity
/// (a database file name for `database_file`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PurgeNoticeView {
    pub id: String,
    pub entity: PurgeNoticeEntityDto,
    pub entity_id: String,
    pub reason: PurgeNoticeReasonDto,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub recorded_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PurgeNoticeList {
    pub items: Vec<PurgeNoticeView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PurgeNoticeDismissRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUsageDayView {
    pub day: String,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub active_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct AppUsageDaysView {
    pub days: Vec<AppUsageDayView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LegacyState {
    Absent,
    Failed {
        error: crate::ApiError,
    },
    Ready {
        schema_version: u32,
    },
    RequiresLegacyUpgrade {
        reason: LegacyUpgradeReason,
        required_app_version: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LegacyUpgradeReason {
    BinStorage,
    Schema {
        #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
        found: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LegacyDatabaseFailure {
    Unavailable,
    InvalidSchema,
    UnsupportedSchema {
        #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
        found: i64,
    },
}
