use serde::{Deserialize, Serialize};

use crate::FileSource;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct BackupHeaderView {
    pub version: u32,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub created_at: i64,
    pub app_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct BackupInspectRequest {
    pub source: FileSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum BackupFailureReason {
    InvalidEnvelope,
    LimitExceeded,
    InvalidPassword,
    Authentication,
    FileUnavailable,
    PermissionDenied,
    Storage,
    VerificationFailed,
    SecretsUnavailable,
    Cancelled,
    RetryRequired,
    RecoveryRequired,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum BackupAvailability {
    Available,
    Missing,
    Unavailable,
    PermissionDenied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct BackupIndexView {
    pub id: String,
    pub uri: String,
    pub header: BackupHeaderView,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub size: u64,
    pub availability: BackupAvailability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct BackupMutationRequest {
    pub id: String,
    pub client_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct BackupRestoreRequest {
    pub source: FileSource,
    pub password: String,
    pub client_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct LegacyDatabaseImportRequest {
    pub client_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackupWarning {
    UnknownArchiveEntry {
        name: String,
    },
    MissingSecret {
        owner: String,
        purpose: String,
    },
    AppSecretUnavailable {
        purpose: String,
        stage: BackupSecretStage,
    },
    /// Image or audio files that were already gone when the backup was made.
    MissingFiles {
        count: u32,
    },
    /// Damaged 2.x records or lost 2.x files that did not come over.
    LeftOut {
        record: LeftOutRecord,
        count: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum LeftOutRecord {
    Chats,
    Messages,
    Characters,
    Personas,
    Lorebooks,
    Files,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum BackupSecretStage {
    Status,
    Store,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct BackupExportRequest {
    pub password: String,
    pub target: Option<crate::FileTarget>,
    pub client_operation_id: String,
}
