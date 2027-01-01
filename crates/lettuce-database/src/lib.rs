//! SQLite migrations and private adapters for domain-owned repository ports.

#![deny(unsafe_op_in_unsafe_fn)]

pub use models::provider_control_adapter::{CertificateImportError, linked_audio_provider_id};

mod change_signal;
mod error_log;
mod settings_api;
pub use change_signal::LibraryKind;
pub use error_log::log_sqlite_errors;
mod job_adapter;
pub(crate) mod job_details_adapter;
pub use job_adapter::ManualSceneImageAdmission;
pub use job_details_adapter::{JobDetailRecord, JobOperation};
mod reset_database;
mod storage_maintenance;
mod usage_adapter;
mod usage_capture_targets;
mod usage_clear;
mod usage_report;
pub use reset_database::{ResetDatabaseError, ResetDatabaseSeed};
mod companion_chat_state_migration;
mod companion_log_migration;
mod companion_memory_run_rehang_migration;
mod companion_pool_retirement;
mod group_companion_chat_state_migration;
mod group_companion_checkpoints;
mod group_companion_log_migration;
#[cfg(test)]
mod migration_tests;
#[cfg(test)]
mod reset_database_tests;
pub use storage_maintenance::StorageMaintenanceError;
mod catalog;
mod companion;
mod conversation;
mod lorebook;
mod media;
mod memory;
mod models;
mod sync;
pub use sync::legacy_conflict_adapter::{
    LegacyConflictCurrent, LegacyConflictField, LegacySyncConflict,
};
mod api_operation_adapter;
mod backup;
mod legacy;
mod tool_arguments;
pub use api_operation_adapter::{ApiOperationError, ApiOperationTransaction};
pub use conversation::conversation_copy_adapter::ConversationCopyLaunch;
pub use conversation::group_companion_adapter::AudienceCorrectionOutcome;
mod purge;

pub use catalog::library_counts::LibraryCounts;
pub use catalog::source_delete::{SourceDeleteError, SourceDeletion};
pub use legacy::*;
pub use models::*;
pub use purge::{PurgeError, PurgeNotice, PurgeNoticeEntity, PurgeNoticeReason, PurgeReceipt};

use std::{path::Path, str::FromStr, sync::Mutex, time::Duration};

use lettuce_media::{
    AssetKind, AssetOrigin, BlobState, MediaAsset, MediaAssetRepository, MediaAssetRepositoryError,
    MediaBlob, MediaBlobRepository, MediaBlobRepositoryError, MediaKind, RetentionClass,
};
use lettuce_models::{
    ModelKind, ModelProfile, ModelProfileRepository, ModelRepositoryError, ProviderAccount,
    ProviderAccountRepository, ProviderConfig, ProviderProtocol, SecretHeader,
    validate_provider_connection,
};
use lettuce_settings::{
    DeviceSettings, DeviceSettingsStore, DeviceUiStateStore, GLOBAL_SETTINGS_FORMAT_VERSION,
    GlobalSettings, GlobalSettingsStore, GlobalSettingsStoreError, SecretOwnerId, SecretRef,
    StoredGlobalSettings,
};
use lettuce_sync::{MediaSyncError, MediaSyncRepository};
use lettuce_types::{
    AssetId, ContentHash, MediaBlobId, ModelProfileId, Page, PageRequest, ProviderAccountId,
    Revision, TimestampMillis,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

const MIGRATION_1: Migration = Migration {
    id: 1,
    step: MigrationStep::Sql(include_str!("../migrations/0001_foundation.sql")),
};

const MIGRATION_2: Migration = Migration {
    id: 2,
    step: MigrationStep::Sql(include_str!("../migrations/0002_media_assets.sql")),
};

const MIGRATION_3: Migration = Migration {
    id: 3,
    step: MigrationStep::Sql(include_str!("../migrations/0003_characters.sql")),
};

const MIGRATION_4: Migration = Migration {
    id: 4,
    step: MigrationStep::Sql(include_str!("../migrations/0004_personas.sql")),
};

const MIGRATION_5: Migration = Migration {
    id: 5,
    step: MigrationStep::Sql(include_str!("../migrations/0005_groups.sql")),
};

const MIGRATION_6: Migration = Migration {
    id: 6,
    step: MigrationStep::Sql(include_str!("../migrations/0006_context.sql")),
};

const MIGRATION_7: Migration = Migration {
    id: 7,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0007_builtin_prompt_entries.sql"
    )),
};

const MIGRATION_8: Migration = Migration {
    id: 8,
    step: MigrationStep::Sql(include_str!("../migrations/0008_conversations.sql")),
};

const MIGRATION_9: Migration = Migration {
    id: 9,
    step: MigrationStep::Sql(include_str!("../migrations/0009_memory.sql")),
};

const MIGRATION_10: Migration = Migration {
    id: 10,
    step: MigrationStep::Sql(include_str!("../migrations/0010_usage.sql")),
};

const MIGRATION_11: Migration = Migration {
    id: 11,
    step: MigrationStep::Sql(include_str!("../migrations/0011_creation.sql")),
};

const MIGRATION_12: Migration = Migration {
    id: 12,
    step: MigrationStep::Sql(include_str!("../migrations/0012_companion_soul.sql")),
};

const MIGRATION_13: Migration = Migration {
    id: 13,
    step: MigrationStep::Sql(include_str!("../migrations/0013_companion_state.sql")),
};

const MIGRATION_14: Migration = Migration {
    id: 14,
    step: MigrationStep::Sql(include_str!("../migrations/0014_speech.sql")),
};

const MIGRATION_15: Migration = Migration {
    id: 15,
    step: MigrationStep::Sql(include_str!("../migrations/0015_whisper_models.sql")),
};

const MIGRATION_16: Migration = Migration {
    id: 16,
    step: MigrationStep::Sql(include_str!("../migrations/0016_asr_learning.sql")),
};

const MIGRATION_17: Migration = Migration {
    id: 17,
    step: MigrationStep::Sql(include_str!("../migrations/0017_tts.sql")),
};

const MIGRATION_18: Migration = Migration {
    id: 18,
    step: MigrationStep::Sql(include_str!("../migrations/0018_tts_synthesis.sql")),
};

const MIGRATION_19: Migration = Migration {
    id: 19,
    step: MigrationStep::Sql(include_str!("../migrations/0019_sync.sql")),
};

const MIGRATION_20: Migration = Migration {
    id: 20,
    step: MigrationStep::Sql(include_str!("../migrations/0020_restore.sql")),
};

const MIGRATION_21: Migration = Migration {
    id: 21,
    step: MigrationStep::Sql(include_str!("../migrations/0021_local_llm.sql")),
};

const MIGRATION_22: Migration = Migration {
    id: 22,
    step: MigrationStep::Sql(include_str!("../migrations/0022_image_generation.sql")),
};

const MIGRATION_23: Migration = Migration {
    id: 23,
    step: MigrationStep::Sql(include_str!("../migrations/0023_group_appearance.sql")),
};

const MIGRATION_24: Migration = Migration {
    id: 24,
    step: MigrationStep::Sql(include_str!("../migrations/0024_scene_cast.sql")),
};

const MIGRATION_25: Migration = Migration {
    id: 25,
    step: MigrationStep::Sql(include_str!("../migrations/0025_group_notes.sql")),
};

const MIGRATION_26: Migration = Migration {
    id: 26,
    step: MigrationStep::Sql(include_str!("../migrations/0026_content_limits.sql")),
};

const MIGRATION_27: Migration = Migration {
    id: 27,
    step: MigrationStep::Sql(include_str!("../migrations/0027_creation_limits.sql")),
};

const MIGRATION_28: Migration = Migration {
    id: 28,
    step: MigrationStep::Sql(include_str!("../migrations/0028_group_companion.sql")),
};

const MIGRATION_29: Migration = Migration {
    id: 29,
    step: MigrationStep::Sql(include_str!("../migrations/0029_group_prompt.sql")),
};

const MIGRATION_30: Migration = Migration {
    id: 30,
    step: MigrationStep::Sql(include_str!("../migrations/0030_roleplay_groups.sql")),
};

const MIGRATION_31: Migration = Migration {
    id: 31,
    step: MigrationStep::Sql(include_str!("../migrations/0031_group_companion_mode.sql")),
};

const MIGRATION_32: Migration = Migration {
    id: 32,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0032_group_companion_memory_settings.sql"
    )),
};

const MIGRATION_33: Migration = Migration {
    id: 33,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0033_group_companion_memory_spaces.sql"
    )),
};

const MIGRATION_34: Migration = Migration {
    id: 34,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0034_group_companion_memory_run.sql"
    )),
};

const MIGRATION_35: Migration = Migration {
    id: 35,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0035_group_companion_growth.sql"
    )),
};

const MIGRATION_36: Migration = Migration {
    id: 36,
    step: MigrationStep::Sql(include_str!("../migrations/0036_creator_media.sql")),
};

const MIGRATION_37: Migration = Migration {
    id: 37,
    step: MigrationStep::Sql(include_str!("../migrations/0037_creator_image_jobs.sql")),
};

const MIGRATION_38: Migration = Migration {
    id: 38,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0038_memory_duplicate_threshold.sql"
    )),
};

const MIGRATION_39: Migration = Migration {
    id: 39,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0039_lorebook_secondary_keywords.sql"
    )),
};

const MIGRATION_40: Migration = Migration {
    id: 40,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0040_memory_duplicate_consolidation.sql"
    )),
};

const MIGRATION_41: Migration = Migration {
    id: 41,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0041_clear_deleted_character_voices.sql"
    )),
};

const MIGRATION_42: Migration = Migration {
    id: 42,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0042_drop_root_branch_inherited_summaries.sql"
    )),
};

const MIGRATION_43: Migration = Migration {
    id: 43,
    step: MigrationStep::Sql(include_str!("../migrations/0043_persona_intro.sql")),
};

const MIGRATION_44: Migration = Migration {
    id: 44,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0044_lorebook_project_covers.sql"
    )),
};

const MIGRATION_45: Migration = Migration {
    id: 45,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0045_summary_checkpoint_text_limit.sql"
    )),
};

const MIGRATION_46: Migration = Migration {
    id: 46,
    step: MigrationStep::Sql(include_str!("../migrations/0046_memory_summary_units.sql")),
};

const MIGRATION_47: Migration = Migration {
    id: 47,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0047_memory_summary_unit_times.sql"
    )),
};

const MIGRATION_48: Migration = Migration {
    id: 48,
    step: MigrationStep::Sql(include_str!("../migrations/0048_cloud_audio_providers.sql")),
};

const MIGRATION_49: Migration = Migration {
    id: 49,
    step: MigrationStep::Sql(include_str!("../migrations/0049_gemini_audio_provider.sql")),
};

const MIGRATION_50: Migration = Migration {
    id: 50,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0050_decouple_effect_invalidations.sql"
    )),
};

const MIGRATION_51: Migration = Migration {
    id: 51,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0051_embedding_dimensions_v6.sql"
    )),
};

const MIGRATION_52: Migration = Migration {
    id: 52,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0052_memory_summary_unit_embeddings.sql"
    )),
};

const MIGRATION_53: Migration = Migration {
    id: 53,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0053_companion_effect_actor_prestate.sql"
    )),
};

const MIGRATION_54: Migration = Migration {
    id: 54,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0054_companion_effect_actor_key.sql"
    )),
};

const MIGRATION_55: Migration = Migration {
    id: 55,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0055_companion_effect_applied_relationship_revision.sql"
    )),
};

const MIGRATION_56: Migration = Migration {
    id: 56,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0056_companion_effect_post_state.sql"
    )),
};

const MIGRATION_57: Migration = Migration {
    id: 57,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0057_companion_message_effects.sql"
    )),
};

const MIGRATION_58: Migration = Migration {
    id: 58,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0058_companion_message_effect_relationship_revision.sql"
    )),
};

const MIGRATION_59: Migration = Migration {
    id: 59,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0059_companion_message_effect_memory_invalidation.sql"
    )),
};

const MIGRATION_60: Migration = Migration {
    id: 60,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0060_suffix_rewind_invalidated_effects.sql"
    )),
};

const MIGRATION_61: Migration = Migration {
    id: 61,
    step: MigrationStep::Rust {
        tag: companion_log_migration::TAG,
        run: companion_log_migration::run,
    },
};

const MIGRATION_62: Migration = Migration {
    id: 62,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0062_companion_message_effect_memory_tracked.sql"
    )),
};

const MIGRATION_63: Migration = Migration {
    id: 63,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0063_companion_session_registration.sql"
    )),
};

const MIGRATION_64: Migration = Migration {
    id: 64,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0064_drop_companion_state_apply_receipts.sql"
    )),
};

const MIGRATION_65: Migration = Migration {
    id: 65,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0065_companion_message_effect_drop_status.sql"
    )),
};

const MIGRATION_66: Migration = Migration {
    id: 66,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0066_companion_message_effect_log_only.sql"
    )),
};

const MIGRATION_67: Migration = Migration {
    id: 67,
    step: MigrationStep::Rust {
        tag: companion_chat_state_migration::TAG,
        run: companion_chat_state_migration::run,
    },
};

const MIGRATION_68: Migration = Migration {
    id: 68,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0068_companion_chat_owned_state.sql"
    )),
};

const MIGRATION_69: Migration = Migration {
    id: 69,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0069_group_companion_persona_relationships.sql"
    )),
};

const MIGRATION_70: Migration = Migration {
    id: 70,
    step: MigrationStep::Rust {
        tag: group_companion_chat_state_migration::TAG,
        run: group_companion_chat_state_migration::run,
    },
};

const MIGRATION_71: Migration = Migration {
    id: 71,
    step: MigrationStep::Rust {
        tag: companion_memory_run_rehang_migration::TAG,
        run: companion_memory_run_rehang_migration::run,
    },
};

const MIGRATION_72: Migration = Migration {
    id: 72,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0072_drop_shared_companion_relationship.sql"
    )),
};

const MIGRATION_73: Migration = Migration {
    id: 73,
    step: MigrationStep::Rust {
        tag: companion_pool_retirement::TAG,
        run: companion_pool_retirement::run,
    },
};

const MIGRATION_74: Migration = Migration {
    id: 74,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0074_companion_message_effect_members.sql"
    )),
};

const MIGRATION_75: Migration = Migration {
    id: 75,
    step: MigrationStep::Rust {
        tag: group_companion_log_migration::TAG,
        run: group_companion_log_migration::run,
    },
};

const MIGRATION_76: Migration = Migration {
    id: 76,
    step: MigrationStep::Rust {
        tag: group_companion_checkpoints::TAG,
        run: group_companion_checkpoints::run,
    },
};

const MIGRATION_77: Migration = Migration {
    id: 77,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0077_conversation_companion_pause.sql"
    )),
};

const MIGRATION_78: Migration = Migration {
    id: 78,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0078_removed_image_import_proofs.sql"
    )),
};

const MIGRATION_79: Migration = Migration {
    id: 79,
    step: MigrationStep::Sql(include_str!("../migrations/0079_creator_sessions.sql")),
};

const MIGRATION_80: Migration = Migration {
    id: 80,
    step: MigrationStep::Sql(include_str!(
        "../migrations/0080_receipts_of_deleted_characters.sql"
    )),
};

const MIGRATIONS: &[Migration] = &[
    MIGRATION_1,
    MIGRATION_2,
    MIGRATION_3,
    MIGRATION_4,
    MIGRATION_5,
    MIGRATION_6,
    MIGRATION_7,
    MIGRATION_8,
    MIGRATION_9,
    MIGRATION_10,
    MIGRATION_11,
    MIGRATION_12,
    MIGRATION_13,
    MIGRATION_14,
    MIGRATION_15,
    MIGRATION_16,
    MIGRATION_17,
    MIGRATION_18,
    MIGRATION_19,
    MIGRATION_20,
    MIGRATION_21,
    MIGRATION_22,
    MIGRATION_23,
    MIGRATION_24,
    MIGRATION_25,
    MIGRATION_26,
    MIGRATION_27,
    MIGRATION_28,
    MIGRATION_29,
    MIGRATION_30,
    MIGRATION_31,
    MIGRATION_32,
    MIGRATION_33,
    MIGRATION_34,
    MIGRATION_35,
    MIGRATION_36,
    MIGRATION_37,
    MIGRATION_38,
    MIGRATION_39,
    MIGRATION_40,
    MIGRATION_41,
    MIGRATION_42,
    MIGRATION_43,
    MIGRATION_44,
    MIGRATION_45,
    MIGRATION_46,
    MIGRATION_47,
    MIGRATION_48,
    MIGRATION_49,
    MIGRATION_50,
    MIGRATION_51,
    MIGRATION_52,
    MIGRATION_53,
    MIGRATION_54,
    MIGRATION_55,
    MIGRATION_56,
    MIGRATION_57,
    MIGRATION_58,
    MIGRATION_59,
    MIGRATION_60,
    MIGRATION_61,
    MIGRATION_62,
    MIGRATION_63,
    MIGRATION_64,
    MIGRATION_65,
    MIGRATION_66,
    MIGRATION_67,
    MIGRATION_68,
    MIGRATION_69,
    MIGRATION_70,
    MIGRATION_71,
    MIGRATION_72,
    MIGRATION_73,
    MIGRATION_74,
    MIGRATION_75,
    MIGRATION_76,
    MIGRATION_77,
    MIGRATION_78,
    MIGRATION_79,
    MIGRATION_80,
];

const PROVIDER_CONFIG_FORMAT_VERSION: u32 = 1;
const MODEL_PROFILE_CONFIG_FORMAT_VERSION: u32 = 1;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionedJson<T> {
    format_version: u32,
    value: T,
}

fn encode_versioned<T: serde::Serialize>(
    value: &T,
    format_version: u32,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&VersionedJson {
        format_version,
        value,
    })
}

fn decode_versioned<T: serde::de::DeserializeOwned>(
    payload: &str,
    expected_format_version: u32,
) -> Result<T, ()> {
    let document = serde_json::from_str::<VersionedJson<T>>(payload).map_err(|_| ())?;
    if document.format_version != expected_format_version {
        return Err(());
    }
    Ok(document.value)
}

fn decode_provider_config(payload: &str) -> Result<ProviderConfig, ()> {
    let value: serde_json::Value = decode_versioned(payload, PROVIDER_CONFIG_FORMAT_VERSION)?;
    let config = serde_json::from_value::<ProviderConfig>(value.clone()).map_err(|_| ())?;
    let allowed_fields = match config {
        ProviderConfig::Standard => &["kind"][..],
        ProviderConfig::ComfyUi(_) => &["kind", "txt2img_workflow", "img2img_workflow"][..],
        ProviderConfig::Ollama(_) => &["kind", "sprout"][..],
        ProviderConfig::Custom(_) => &[
            "kind",
            "chat_path",
            "models_path",
            "model_list",
            "streaming",
            "auth",
            "roles",
            "merge_same_role_messages",
            "send_chat_template_kwargs",
            "tool_choice_mode",
            "image",
        ][..],
    };
    let object = value.as_object().ok_or(())?;
    if object
        .keys()
        .all(|field| allowed_fields.contains(&field.as_str()))
    {
        Ok(config)
    } else {
        Err(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    #[error("database file is unavailable")]
    File(#[from] std::io::Error),
    #[error("database operation failed")]
    Sql(rusqlite::Error),
    #[error("database lock is unavailable")]
    Lock,
    #[error("this database file has been kept and no longer accepts writes")]
    WriteFenced,
    #[error("database connection is closed")]
    Closed,
    #[error("database must be fenced before its connections close")]
    WriteFenceRequired,
    #[error("foreign key enforcement was lost; the database must be reopened")]
    ForeignKeysLost,
    #[error("applied migration {id} has a different checksum")]
    MigrationChecksum { id: u32 },
    #[error("the database was written by a newer build (migration {id})")]
    NewerSchema { id: u32 },
    #[error("a data migration could not transform stored data: {0}")]
    DataMigration(String),
}

impl From<rusqlite::Error> for DatabaseError {
    fn from(error: rusqlite::Error) -> Self {
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ReadOnly) {
            Self::WriteFenced
        } else {
            Self::Sql(error)
        }
    }
}

mod write_fence;
pub use write_fence::DatabaseWriteFence;

mod database_file;
pub use database_file::DatabaseFileDeletionPermit;

pub struct Database {
    connection: Mutex<Connection>,
    closed: std::sync::atomic::AtomicBool,
    changes: std::sync::Arc<change_signal::ChangeSignal>,
    /// Set when foreign key enforcement could not be restored after a purge;
    /// every later use of the connection then fails.
    foreign_keys_lost: std::sync::atomic::AtomicBool,
    usage_delete_allowed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    legacy_media_proof_restore_allowed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _file_use: Option<database_file::DatabaseFileUse>,
    write_access: Option<write_fence::FileWriteAccess>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Database").finish_non_exhaustive()
    }
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DatabaseError> {
        let write_access = write_fence::FileWriteAccess::new(path.as_ref());
        let write_use = write_access.acquire()?;
        if write_access.fenced()? {
            return Err(DatabaseError::WriteFenced);
        }
        let file_use = database_file::DatabaseFileUse::open(path.as_ref())?;
        let mut connection = Connection::open(path)?;
        refuse_newer_schema(&connection, MIGRATIONS)?;
        configure(&connection, true)?;
        apply_migrations(&mut connection, MIGRATIONS)?;
        initialize_settings(&connection)?;
        rebaseline_sync_journal(&mut connection)?;
        let usage_delete_allowed = usage_clear::install_guard(&connection)?;
        let legacy_media_proof_restore_allowed =
            legacy::legacy_import_backup_adapter::install_guard(&connection)?;
        let changes = change_signal::ChangeSignal::install(&connection)?;
        drop(write_use);
        Ok(Self {
            connection: Mutex::new(connection),
            closed: std::sync::atomic::AtomicBool::new(false),
            changes,
            foreign_keys_lost: std::sync::atomic::AtomicBool::new(false),
            usage_delete_allowed,
            legacy_media_proof_restore_allowed,
            _file_use: Some(file_use),
            write_access: Some(write_access),
        })
    }

    pub fn open_in_memory() -> Result<Self, DatabaseError> {
        Self::open_in_memory_with(MIGRATIONS)
    }

    /// An in-memory database whose schema stops just before the given migration.
    #[cfg(test)]
    pub(crate) fn open_in_memory_before_migration(id: u32) -> Result<Self, DatabaseError> {
        let mut migrations: Vec<Migration> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.id < id)
            .collect();
        // Tests of 0067 to 0073 fill these databases with today's code, which knows only the log table of 0074.
        if (67..74).contains(&id) {
            migrations.push(MIGRATION_74);
        }
        // Today's code writes the pause column of 0077 with every chat.
        if id < 77 {
            migrations.push(MIGRATION_77);
        }
        Self::open_in_memory_with(&migrations)
    }

    /// Brings a database opened before some migration up to the schema just before the given one.
    #[cfg(test)]
    pub(crate) fn apply_migrations_before(&self, id: u32) -> Result<(), DatabaseError> {
        let count = MIGRATIONS
            .iter()
            .take_while(|migration| migration.id < id)
            .count();
        let mut connection = self.connection.lock().map_err(|_| DatabaseError::Lock)?;
        apply_migrations(&mut connection, &MIGRATIONS[..count])
    }

    /// Brings a database opened before some migration up to the current schema.
    #[cfg(test)]
    pub(crate) fn apply_remaining_migrations(&self) -> Result<(), DatabaseError> {
        let mut connection = self.connection.lock().map_err(|_| DatabaseError::Lock)?;
        apply_migrations(&mut connection, MIGRATIONS)
    }

    fn open_in_memory_with(migrations: &[Migration]) -> Result<Self, DatabaseError> {
        let mut connection = Connection::open_in_memory()?;
        refuse_newer_schema(&connection, MIGRATIONS)?;
        configure(&connection, false)?;
        apply_migrations(&mut connection, migrations)?;
        initialize_settings(&connection)?;
        rebaseline_sync_journal(&mut connection)?;
        let usage_delete_allowed = usage_clear::install_guard(&connection)?;
        let legacy_media_proof_restore_allowed =
            legacy::legacy_import_backup_adapter::install_guard(&connection)?;
        let changes = change_signal::ChangeSignal::install(&connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
            closed: std::sync::atomic::AtomicBool::new(false),
            changes,
            foreign_keys_lost: std::sync::atomic::AtomicBool::new(false),
            usage_delete_allowed,
            legacy_media_proof_restore_allowed,
            _file_use: None,
            write_access: None,
        })
    }

    pub fn is_file_write_fenced(&self) -> Result<bool, DatabaseError> {
        self.write_access
            .as_ref()
            .map(write_fence::FileWriteAccess::fenced)
            .transpose()
            .map(|fenced| fenced.unwrap_or(false))
    }

    pub fn defer_wal_autocheckpoint(&self) -> Result<u32, DatabaseError> {
        let connection = self.connection()?;
        let pages = connection.query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))?;
        connection.pragma_update(None, "wal_autocheckpoint", 0)?;
        Ok(pages)
    }

    pub fn resume_wal_autocheckpoint(&self, pages: u32) -> Result<(), DatabaseError> {
        let connection = self.connection()?;
        connection.pragma_update(None, "wal_autocheckpoint", pages)?;
        Ok(())
    }

    #[track_caller]
    fn connection(&self) -> Result<write_fence::DatabaseConnection<'_>, DatabaseError> {
        let source = std::panic::Location::caller();
        if self
            .foreign_keys_lost
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(DatabaseError::ForeignKeysLost);
        }
        let started = std::time::Instant::now();
        let connection = self.connection.lock().map_err(|_| DatabaseError::Lock)?;
        let waited_ms = started.elapsed().as_millis();
        if waited_ms >= 100 {
            tracing::debug!(waited_ms, %source, "waited for the database");
        }
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(DatabaseError::Closed);
        }
        write_fence::DatabaseConnection::new(connection, self.write_access.as_ref(), source)
    }
}

const DATABASE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

fn configure(connection: &Connection, persistent: bool) -> rusqlite::Result<()> {
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.busy_timeout(DATABASE_BUSY_TIMEOUT)?;
    if persistent {
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Migration {
    id: u32,
    step: MigrationStep,
}

/// What a migration does: run a static SQL script, or run a Rust routine that
/// may itself execute SQL for data manipulation the schema language cannot
/// express (decoding a column, computing a value from the app's own types,
/// rewriting rows). Either way it runs inside the one migration transaction.
#[derive(Clone, Copy)]
enum MigrationStep {
    Sql(&'static str),
    Rust {
        /// Stable identity folded into the ledger checksum so a Rust migration is
        /// locked like an SQL one; bump it when the routine's outcome changes.
        tag: &'static str,
        run: fn(&rusqlite::Transaction<'_>) -> Result<(), DatabaseError>,
    },
}

impl Migration {
    /// The text whose hash the ledger stores, so a changed migration is caught:
    /// the SQL script itself, or a Rust migration's version tag.
    fn checksum_source(&self) -> &'static str {
        match self.step {
            MigrationStep::Sql(sql) => sql,
            MigrationStep::Rust { tag, .. } => tag,
        }
    }

    /// Runs the migration against the open transaction.
    fn apply(&self, transaction: &rusqlite::Transaction<'_>) -> Result<(), DatabaseError> {
        match self.step {
            MigrationStep::Sql(sql) => {
                transaction.execute_batch(sql)?;
                Ok(())
            }
            MigrationStep::Rust { run, .. } => run(transaction),
        }
    }
}

fn migration_checksum(sql: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in sql.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("fnv1a64:{hash:016x}")
}

/// Refuses a database that already holds a migration this build does not
/// know. It runs before any pragma or migration touches the file.
fn refuse_newer_schema(
    connection: &Connection,
    migrations: &[Migration],
) -> Result<(), DatabaseError> {
    connection.busy_timeout(DATABASE_BUSY_TIMEOUT)?;
    let tracked = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migrations'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !tracked {
        return Ok(());
    }
    let unknown = connection
        .prepare("SELECT id FROM schema_migrations ORDER BY id")?
        .query_map([], |row| row.get::<_, u32>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|id| !migrations.iter().any(|migration| migration.id == *id));
    match unknown {
        Some(id) => Err(DatabaseError::NewerSchema { id }),
        None => Ok(()),
    }
}

fn apply_migrations(
    connection: &mut Connection,
    migrations: &[Migration],
) -> Result<(), DatabaseError> {
    let history_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'schema_migrations')",
        [],
        |row| row.get(0),
    )?;
    let mut rebuild = false;
    for migration in migrations.iter().filter(|migration| {
        matches!(
            migration.id,
            26 | 27 | 35 | 45 | 48 | 49 | 50 | 54 | 63 | 66 | 68
        )
    }) {
        let applied = history_exists
            && connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE id = ?1)",
                [migration.id],
                |row| row.get::<_, bool>(0),
            )?;
        rebuild |= !applied;
    }
    if !rebuild {
        return apply_migration_transaction(connection, migrations, false);
    }
    // Rebuild tables using SQLite's create/copy/drop/rename procedure. Foreign
    // keys must be disabled before the transaction to prevent cascade deletes;
    // legacy rename keeps existing views and cross-table triggers intact.
    // A concurrent opener can wait through the entire table rebuild, including
    // the migration's foreign-key check, before it can verify the migration ledger.
    connection.busy_timeout(Duration::from_secs(60))?;
    let result = (|| {
        connection.pragma_update(None, "foreign_keys", false)?;
        connection.pragma_update(None, "legacy_alter_table", true)?;
        apply_migration_transaction(connection, migrations, true)
    })();
    let restore_rename = connection.pragma_update(None, "legacy_alter_table", false);
    let restore_foreign_keys = connection.pragma_update(None, "foreign_keys", true);
    let restore_timeout = connection.busy_timeout(DATABASE_BUSY_TIMEOUT);
    restore_rename?;
    restore_foreign_keys?;
    restore_timeout?;
    result
}

fn apply_migration_transaction(
    connection: &mut Connection,
    migrations: &[Migration],
    rebuilt: bool,
) -> Result<(), DatabaseError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
         id INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied_at INTEGER NOT NULL\
         ) STRICT;",
    )?;
    let mut applied = Vec::new();
    for migration in migrations {
        let checksum = migration_checksum(migration.checksum_source());
        let existing = transaction
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE id = ?1",
                [migration.id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(existing) = existing {
            if existing != checksum {
                return Err(DatabaseError::MigrationChecksum { id: migration.id });
            }
            continue;
        }
        migration.apply(&transaction).inspect_err(
            |error| tracing::error!(id = migration.id, %error, "database migration failed"),
        )?;
        applied.push(migration.id);
        transaction.execute(
            "INSERT INTO schema_migrations (id, checksum, applied_at) VALUES (?1, ?2, ?3)",
            params![migration.id, checksum, now()?.get()],
        )?;
    }
    if rebuilt {
        let mut check = transaction.prepare("PRAGMA foreign_key_check")?;
        if check.query([])?.next()?.is_some() {
            tracing::error!("a database migration left broken references");
            return Err(rusqlite::Error::InvalidQuery.into());
        }
    }
    transaction.commit()?;
    if !applied.is_empty() {
        tracing::info!(?applied, "database migrations applied");
    }
    Ok(())
}

fn initialize_settings(connection: &Connection) -> Result<(), DatabaseError> {
    let now = now()?.get();
    let payload = serde_json::to_string(&GlobalSettings::default())
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let sampler = lettuce_models::ModelSettingsLayer {
        chat_parameters: lettuce_models::ChatParameterProfile {
            max_output_tokens: Some(2048),
            ..Default::default()
        },
        ..Default::default()
    };
    let sampler = serde_json::to_string(&sampler).map_err(|_| rusqlite::Error::InvalidQuery)?;
    connection.execute(
        "INSERT OR IGNORE INTO app_settings \
         (id, default_model_profile_id, format_version, payload_json, model_settings_json, revision, created_at, updated_at) \
         VALUES (1, NULL, ?1, ?2, ?4, 1, ?3, ?3)",
        params![GLOBAL_SETTINGS_FORMAT_VERSION, payload, now, sampler],
    )?;
    Ok(())
}

fn rebaseline_sync_journal(connection: &mut Connection) -> Result<(), DatabaseError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::sync::sync_adapter::rebaseline_journal_if_format_changed(&transaction, now()?)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    transaction.commit()?;
    Ok(())
}

fn now() -> Result<TimestampMillis, rusqlite::Error> {
    TimestampMillis::now().map_err(|_| rusqlite::Error::InvalidQuery)
}

fn parse_id<T: FromStr>(value: String) -> Result<T, rusqlite::Error> {
    value.parse().map_err(|_| rusqlite::Error::InvalidQuery)
}

fn to_revision(value: i64) -> Result<Revision, rusqlite::Error> {
    u64::try_from(value)
        .map(Revision::new)
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn to_u64(value: i64) -> Result<u64, rusqlite::Error> {
    u64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

/// Unselects deleted model profiles inside the settings payload (help me
/// reply, lorebook generator, image features), which has no foreign key.
fn clear_deleted_settings_models(
    connection: &Connection,
    removed: impl Fn(ModelProfileId) -> bool,
) -> Result<(), rusqlite::Error> {
    let (format_version, payload): (u32, String) = connection.query_row(
        "SELECT format_version, payload_json FROM app_settings WHERE id=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if format_version != GLOBAL_SETTINGS_FORMAT_VERSION {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut settings: GlobalSettings =
        serde_json::from_str(&payload).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if settings.clear_model_profiles(removed) {
        connection.execute(
            "UPDATE app_settings SET payload_json=?1, revision=revision+1, updated_at=?2 WHERE id=1",
            params![
                serde_json::to_string(&settings).map_err(|_| rusqlite::Error::InvalidQuery)?,
                now()?.get()
            ],
        )?;
    }
    Ok(())
}

fn to_i64(value: u64) -> Result<i64, rusqlite::Error> {
    i64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

/// Empty global model settings store NULL.
pub(crate) fn encode_global_model_settings(
    settings: &lettuce_models::ModelSettingsLayer,
) -> Result<Option<String>, serde_json::Error> {
    (!settings.is_empty())
        .then(|| serde_json::to_string(settings))
        .transpose()
}

pub(crate) fn decode_global_model_settings(
    value: Option<String>,
) -> Result<lettuce_models::ModelSettingsLayer, rusqlite::Error> {
    let settings: lettuce_models::ModelSettingsLayer = value
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|_| rusqlite::Error::InvalidQuery)?
        .unwrap_or_default();
    settings
        .validate()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(settings)
}

impl lettuce_models::GlobalModelSettingsRepository for Database {
    fn global_model_settings(
        &self,
    ) -> Result<(lettuce_models::ModelSettingsLayer, Revision), ModelRepositoryError> {
        self.connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?
            .query_row(
                "SELECT model_settings_json, revision FROM app_settings WHERE id = 1",
                [],
                |row| {
                    Ok((
                        decode_global_model_settings(row.get(0)?)?,
                        to_revision(row.get(1)?)?,
                    ))
                },
            )
            .map_err(|error| match error {
                rusqlite::Error::InvalidQuery => ModelRepositoryError::InvalidData {
                    reason: "global model settings: a stored value is not recognised".to_owned(),
                },
                _ => ModelRepositoryError::Storage {
                    reason: "global model settings: a stored value is not recognised".to_owned(),
                },
            })
    }

    fn save_global_model_settings(
        &self,
        settings: lettuce_models::ModelSettingsLayer,
        expected_revision: Revision,
        at: TimestampMillis,
    ) -> Result<Revision, ModelRepositoryError> {
        settings
            .validate()
            .map_err(|error| ModelRepositoryError::InvalidData {
                reason: error.to_string(),
            })?;
        let payload = encode_global_model_settings(&settings).map_err(|error| {
            ModelRepositoryError::InvalidData {
                reason: error.to_string(),
            }
        })?;
        let next = expected_revision
            .next()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let changed = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage { reason: error.to_string() })?
            .execute(
                "UPDATE app_settings SET model_settings_json=?1, revision=?2, updated_at=?3 WHERE id=1 AND revision=?4",
                params![
                    payload,
                    i64::try_from(next.get()).map_err(|error| ModelRepositoryError::Storage {
                        reason: error.to_string(),
                    })?,
                    at.get(),
                    i64::try_from(expected_revision.get()).map_err(|error| ModelRepositoryError::Storage {
                        reason: error.to_string(),
                    })?
                ],
            )
            .map_err(|error| ModelRepositoryError::Storage { reason: error.to_string() })?;
        if changed != 1 {
            return Err(ModelRepositoryError::StaleRevision);
        }
        Ok(next)
    }
}

/// The application settings row as one synced snapshot: preferences, the
/// selected defaults and the app-wide model settings layer.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncAppSettings {
    pub settings: GlobalSettings,
    pub default_model_profile_id: Option<ModelProfileId>,
    pub default_prompt_document_id: Option<lettuce_types::PromptDocumentId>,
    pub dynamic_memory_model_profile_id: Option<ModelProfileId>,
    pub group_speaker_model_profile_id: Option<ModelProfileId>,
    pub model_settings: lettuce_models::ModelSettingsLayer,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

pub(crate) fn sync_load_app_settings(
    database: &Connection,
) -> Result<SyncAppSettings, rusqlite::Error> {
    database.query_row(
        "SELECT default_model_profile_id, dynamic_memory_model_profile_id, group_speaker_model_profile_id, default_prompt_document_id, format_version, payload_json, model_settings_json, revision, created_at, updated_at \
         FROM app_settings WHERE id = 1",
        [],
        |row| {
            if row.get::<_, u32>(4)? != GLOBAL_SETTINGS_FORMAT_VERSION {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(SyncAppSettings {
                settings: serde_json::from_str(&row.get::<_, String>(5)?)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                default_model_profile_id: row.get::<_, Option<String>>(0)?.map(parse_id).transpose()?,
                dynamic_memory_model_profile_id: row
                    .get::<_, Option<String>>(1)?
                    .map(parse_id)
                    .transpose()?,
                group_speaker_model_profile_id: row
                    .get::<_, Option<String>>(2)?
                    .map(parse_id)
                    .transpose()?,
                default_prompt_document_id: row
                    .get::<_, Option<String>>(3)?
                    .map(parse_id)
                    .transpose()?,
                model_settings: decode_global_model_settings(row.get(6)?)?,
                revision: to_revision(row.get(7)?)?,
                created_at: TimestampMillis::new(row.get(8)?),
                updated_at: TimestampMillis::new(row.get(9)?),
            })
        },
    )
}

/// Writes synced application settings exactly. A selected model or prompt
/// deleted on this device is cleared instead of blocking the origin's later
/// changes; the next scan journals the cleared selection.
pub(crate) fn sync_write_app_settings(
    connection: &Connection,
    snapshot: &SyncAppSettings,
) -> Result<(), rusqlite::Error> {
    snapshot
        .model_settings
        .validate()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !snapshot.settings.within_bounds() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let present = |table: &str, id: Option<String>| -> Result<Option<String>, rusqlite::Error> {
        let Some(id) = id else { return Ok(None) };
        let exists: bool = connection.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?1)"),
            [&id],
            |row| row.get(0),
        )?;
        let kind = if table == "model_profiles" {
            "model_profile"
        } else {
            "prompt"
        };
        if !exists && crate::sync::sync_adapter::entity_deferred(connection, kind, &id)? {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(exists.then_some(id))
    };
    let mut settings = snapshot.settings.clone();
    let mut absent = Vec::new();
    for selected in settings.selected_model_profiles().into_iter().flatten() {
        if present("model_profiles", Some(selected.to_string()))?.is_none() {
            absent.push(selected);
        }
    }
    settings.clear_model_profiles(|id| absent.contains(&id));
    connection.execute(
        "UPDATE app_settings SET default_model_profile_id=?1, dynamic_memory_model_profile_id=?2, \
         group_speaker_model_profile_id=?3, default_prompt_document_id=?4, payload_json=?5, \
         model_settings_json=?6, revision=?7, created_at=?8, updated_at=?9 WHERE id=1",
        params![
            present(
                "model_profiles",
                snapshot.default_model_profile_id.map(|id| id.to_string())
            )?,
            present(
                "model_profiles",
                snapshot
                    .dynamic_memory_model_profile_id
                    .map(|id| id.to_string())
            )?,
            present(
                "model_profiles",
                snapshot
                    .group_speaker_model_profile_id
                    .map(|id| id.to_string())
            )?,
            present(
                "prompt_documents",
                snapshot.default_prompt_document_id.map(|id| id.to_string())
            )?,
            serde_json::to_string(&settings).map_err(|_| rusqlite::Error::InvalidQuery)?,
            encode_global_model_settings(&snapshot.model_settings)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            to_i64(snapshot.revision.get())?,
            snapshot.created_at.get(),
            snapshot.updated_at.get(),
        ],
    )?;
    Ok(())
}

/// Writes the app shell's install state inside `transaction`.
pub(crate) fn write_device_ui_state(
    transaction: &Connection,
    state: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), rusqlite::Error> {
    let state = serde_json::to_string(state).map_err(|_| rusqlite::Error::InvalidQuery)?;
    transaction.execute(
        "INSERT INTO device_ui_state (id, state_json, updated_at) VALUES (1, ?1, ?2) \
         ON CONFLICT(id) DO UPDATE SET state_json = excluded.state_json, updated_at = excluded.updated_at",
        params![state, now().map_err(|_| rusqlite::Error::InvalidQuery)?.get()],
    )?;
    Ok(())
}

/// Replaces device settings inside a transaction.
pub(crate) fn replace_device_settings_in(
    transaction: &Connection,
    settings: &DeviceSettings,
) -> Result<(), rusqlite::Error> {
    settings
        .validate()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let settings = serde_json::to_string(settings).map_err(|_| rusqlite::Error::InvalidQuery)?;
    transaction.execute(
        "INSERT INTO device_settings (id, settings_json, updated_at, revision) VALUES (1, ?1, ?2, 2) \
         ON CONFLICT(id) DO UPDATE SET settings_json = excluded.settings_json, updated_at = excluded.updated_at, revision = device_settings.revision + 1",
        params![settings, now().map_err(|_| rusqlite::Error::InvalidQuery)?.get()],
    )?;
    Ok(())
}

pub(crate) fn read_device_settings(
    connection: &Connection,
) -> Result<DeviceSettings, GlobalSettingsStoreError> {
    let settings: Option<String> = connection
        .query_row(
            "SELECT settings_json FROM device_settings WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| GlobalSettingsStoreError::Storage {
            reason: error.to_string(),
        })?;
    settings.map_or_else(
        || Ok(DeviceSettings::default()),
        |settings| {
            serde_json::from_str(&settings).map_err(|error| GlobalSettingsStoreError::InvalidData {
                reason: error.to_string(),
            })
        },
    )
}

impl DeviceSettingsStore for Database {
    fn update_device_settings(
        &self,
        update: &dyn Fn(&mut DeviceSettings),
    ) -> Result<(), GlobalSettingsStoreError> {
        let mut connection =
            self.connection()
                .map_err(|error| GlobalSettingsStoreError::Storage {
                    reason: error.to_string(),
                })?;
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        let mut settings = read_device_settings(&transaction)?;
        update(&mut settings);
        settings.validate()?;
        replace_device_settings_in(&transaction, &settings).map_err(|error| {
            GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            }
        })?;
        transaction
            .commit()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })
    }

    fn load_device_settings(&self) -> Result<DeviceSettings, GlobalSettingsStoreError> {
        let connection = self
            .connection()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        read_device_settings(&connection)
    }
}

impl DeviceUiStateStore for Database {
    fn load_device_ui_state(
        &self,
    ) -> Result<serde_json::Map<String, serde_json::Value>, GlobalSettingsStoreError> {
        let connection = self
            .connection()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        let state: Option<String> = connection
            .query_row(
                "SELECT state_json FROM device_ui_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        state.map_or_else(
            || Ok(serde_json::Map::new()),
            |state| {
                serde_json::from_str(&state).map_err(|error| {
                    GlobalSettingsStoreError::InvalidData {
                        reason: error.to_string(),
                    }
                })
            },
        )
    }

    fn save_device_ui_state(
        &self,
        state: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), GlobalSettingsStoreError> {
        let connection = self
            .connection()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        write_device_ui_state(&connection, &state).map_err(|error| match error {
            rusqlite::Error::SqliteFailure(failure, _)
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                GlobalSettingsStoreError::InvalidData {
                    reason: "save device ui state: a value failed validation".to_owned(),
                }
            }
            _ => GlobalSettingsStoreError::Storage {
                reason: "save device ui state: a stored value is not recognised".to_owned(),
            },
        })
    }
}

impl GlobalSettingsStore for Database {
    fn load(&self) -> Result<StoredGlobalSettings, GlobalSettingsStoreError> {
        self.connection()
            .map_err(|error| GlobalSettingsStoreError::Storage { reason: error.to_string() })?
            .query_row(
                "SELECT default_model_profile_id, dynamic_memory_model_profile_id, group_speaker_model_profile_id, default_prompt_document_id, format_version, payload_json, revision, created_at, updated_at \
                 FROM app_settings WHERE id = 1",
                [],
                |row| {
                    let format_version: u32 = row.get(4)?;
                    if format_version != GLOBAL_SETTINGS_FORMAT_VERSION {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                    let payload: String = row.get(5)?;
                    Ok(StoredGlobalSettings {
                        settings: serde_json::from_str(&payload)
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        default_model_profile_id: row
                            .get::<_, Option<String>>(0)?
                            .map(parse_id)
                            .transpose()?,
                        default_prompt_document_id: row
                            .get::<_, Option<String>>(3)?
                            .map(parse_id)
                            .transpose()?,
                        dynamic_memory_model_profile_id: row
                            .get::<_, Option<String>>(1)?
                            .map(parse_id)
                            .transpose()?,
                        group_speaker_model_profile_id: row
                            .get::<_, Option<String>>(2)?
                            .map(parse_id)
                            .transpose()?,
                        revision: to_revision(row.get(6)?)?,
                        created_at: TimestampMillis::new(row.get(7)?),
                        updated_at: TimestampMillis::new(row.get(8)?),
                    })
                },
            )
            .map_err(|error| match error {
                rusqlite::Error::InvalidQuery => GlobalSettingsStoreError::InvalidData {
                    reason: "load: a stored value is not recognised".to_owned(),
                },
                _ => GlobalSettingsStoreError::Storage {
                    reason: "load: a stored value is not recognised".to_owned(),
                },
            })
    }

    fn save(
        &self,
        settings: GlobalSettings,
        default_model_profile_id: Option<ModelProfileId>,
        expected_revision: Revision,
    ) -> Result<StoredGlobalSettings, GlobalSettingsStoreError> {
        if !settings.within_bounds() {
            return Err(GlobalSettingsStoreError::InvalidData {
                reason: "save: a value failed validation".to_owned(),
            });
        }
        let payload = serde_json::to_string(&settings).map_err(|error| {
            GlobalSettingsStoreError::InvalidData {
                reason: error.to_string(),
            }
        })?;
        let next = expected_revision
            .next()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        let connection = self
            .connection()
            .map_err(|error| GlobalSettingsStoreError::Storage {
                reason: error.to_string(),
            })?;
        let changed = connection
            .execute(
                "UPDATE app_settings SET default_model_profile_id=?1, payload_json=?2, \
                 revision=?3, updated_at=?4 WHERE id=1 AND revision=?5",
                params![
                    default_model_profile_id.map(|id| id.to_string()),
                    payload,
                    to_i64(next.get()).map_err(|error| GlobalSettingsStoreError::Storage {
                        reason: error.to_string(),
                    })?,
                    now()
                        .map_err(|error| GlobalSettingsStoreError::Storage {
                            reason: error.to_string(),
                        })?
                        .get(),
                    to_i64(expected_revision.get()).map_err(|error| {
                        GlobalSettingsStoreError::Storage {
                            reason: error.to_string(),
                        }
                    })?
                ],
            )
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(code, _)
                    if code.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    GlobalSettingsStoreError::ModelProfileMissing
                }
                _ => GlobalSettingsStoreError::Storage {
                    reason: "save: a stored value is not recognised".to_owned(),
                },
            })?;
        drop(connection);
        if changed == 0 {
            return Err(GlobalSettingsStoreError::StaleRevision);
        }
        self.load()
    }

    fn set_dynamic_memory_model_profile(
        &self,
        model_profile_id: Option<ModelProfileId>,
        expected_revision: Revision,
    ) -> Result<StoredGlobalSettings, GlobalSettingsStoreError> {
        let current = self.load()?;
        if current.revision != expected_revision {
            return Err(GlobalSettingsStoreError::StaleRevision);
        }
        if current.dynamic_memory_model_profile_id == model_profile_id {
            return Ok(current);
        }
        let changed = self
            .connection()
            .map_err(|error| GlobalSettingsStoreError::Storage { reason: error.to_string() })?
            .execute(
                "UPDATE app_settings SET dynamic_memory_model_profile_id=?1, revision=revision+1, updated_at=?2 WHERE id=1 AND revision=?3",
                params![
                    model_profile_id.map(|id| id.to_string()),
                    now().map_err(|error| GlobalSettingsStoreError::Storage {
                        reason: error.to_string(),
                    })?.get(),
                    to_i64(expected_revision.get()).map_err(|error| GlobalSettingsStoreError::Storage {
                        reason: error.to_string(),
                    })?,
                ],
            )
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(code, _)
                    if code.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    GlobalSettingsStoreError::ModelProfileMissing
                }
                _ => GlobalSettingsStoreError::Storage {
                    reason: "set dynamic memory model profile: a stored value is not recognised".to_owned(),
                },
            })?;
        if changed == 0 {
            return Err(GlobalSettingsStoreError::StaleRevision);
        }
        self.load()
    }

    fn set_group_speaker_model_profile(
        &self,
        model_profile_id: Option<ModelProfileId>,
        expected_revision: Revision,
    ) -> Result<StoredGlobalSettings, GlobalSettingsStoreError> {
        let current = self.load()?;
        if current.revision != expected_revision {
            return Err(GlobalSettingsStoreError::StaleRevision);
        }
        if current.group_speaker_model_profile_id == model_profile_id {
            return Ok(current);
        }
        let changed = self
            .connection()
            .map_err(|error| GlobalSettingsStoreError::Storage { reason: error.to_string() })?
            .execute(
                "UPDATE app_settings SET group_speaker_model_profile_id=?1, revision=revision+1, updated_at=?2 WHERE id=1 AND revision=?3",
                params![
                    model_profile_id.map(|id| id.to_string()),
                    now().map_err(|error| GlobalSettingsStoreError::Storage {
                        reason: error.to_string(),
                    })?.get(),
                    to_i64(expected_revision.get()).map_err(|error| GlobalSettingsStoreError::Storage {
                        reason: error.to_string(),
                    })?,
                ],
            )
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(code, _)
                    if code.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    GlobalSettingsStoreError::ModelProfileMissing
                }
                _ => GlobalSettingsStoreError::Storage {
                    reason: "set group speaker model profile: a stored value is not recognised".to_owned(),
                },
            })?;
        if changed == 0 {
            return Err(GlobalSettingsStoreError::StaleRevision);
        }
        self.load()
    }
}

impl Database {
    /// Selects the app default prompt under the settings revision; a prompt
    /// that does not exist is rejected as `InvalidData`.
    pub fn set_default_prompt_document(
        &self,
        prompt_id: Option<lettuce_types::PromptDocumentId>,
        expected_revision: Revision,
    ) -> Result<StoredGlobalSettings, GlobalSettingsStoreError> {
        let current = self.load()?;
        if current.revision != expected_revision {
            return Err(GlobalSettingsStoreError::StaleRevision);
        }
        if current.default_prompt_document_id == prompt_id {
            return Ok(current);
        }
        let changed = self
            .connection()
            .map_err(|error| GlobalSettingsStoreError::Storage { reason: error.to_string() })?
            .execute(
                "UPDATE app_settings SET default_prompt_document_id=?1, revision=revision+1, updated_at=?2 WHERE id=1 AND revision=?3",
                params![
                    prompt_id.map(|id| id.to_string()),
                    now().map_err(|error| GlobalSettingsStoreError::Storage {
                        reason: error.to_string(),
                    })?.get(),
                    to_i64(expected_revision.get()).map_err(|error| GlobalSettingsStoreError::Storage {
                        reason: error.to_string(),
                    })?,
                ],
            )
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(code, _)
                    if code.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    GlobalSettingsStoreError::InvalidData {
                        reason: "set default prompt document: a value failed validation".to_owned(),
                    }
                }
                _ => GlobalSettingsStoreError::Storage {
                    reason: "set default prompt document: a stored value is not recognised".to_owned(),
                },
            })?;
        if changed == 0 {
            return Err(GlobalSettingsStoreError::StaleRevision);
        }
        self.load()
    }
}

fn provider_protocol_name(value: ProviderProtocol) -> &'static str {
    match value {
        ProviderProtocol::OpenAiCompatible => "open_ai_compatible",
        ProviderProtocol::Anthropic => "anthropic",
        ProviderProtocol::Gemini => "gemini",
        ProviderProtocol::Ollama => "ollama",
        ProviderProtocol::LlamaCpp => "llama_cpp",
        ProviderProtocol::StableDiffusion => "stable_diffusion",
    }
}

fn parse_provider_protocol(value: &str) -> rusqlite::Result<ProviderProtocol> {
    match value {
        "open_ai_compatible" => Ok(ProviderProtocol::OpenAiCompatible),
        "anthropic" => Ok(ProviderProtocol::Anthropic),
        "gemini" => Ok(ProviderProtocol::Gemini),
        "ollama" => Ok(ProviderProtocol::Ollama),
        "llama_cpp" => Ok(ProviderProtocol::LlamaCpp),
        "stable_diffusion" => Ok(ProviderProtocol::StableDiffusion),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn model_kind_name(value: ModelKind) -> &'static str {
    match value {
        ModelKind::Chat => "chat",
        ModelKind::Image => "image",
        ModelKind::Embedding => "embedding",
        ModelKind::Speech => "speech",
    }
}

fn parse_model_kind(value: &str) -> rusqlite::Result<ModelKind> {
    match value {
        "chat" => Ok(ModelKind::Chat),
        "image" => Ok(ModelKind::Image),
        "embedding" => Ok(ModelKind::Embedding),
        "speech" => Ok(ModelKind::Speech),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn secret_ref_from_text(value: String) -> rusqlite::Result<SecretRef> {
    uuid::Uuid::parse_str(&value)
        .map(SecretRef::from_uuid)
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn secret_owner_id_from_text(value: String) -> rusqlite::Result<SecretOwnerId> {
    uuid::Uuid::parse_str(&value)
        .map(SecretOwnerId::from_uuid)
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn provider_from_row(row: &Row<'_>) -> rusqlite::Result<ProviderAccount> {
    let secret_headers: String = row.get(8)?;
    let config: String = row.get(9)?;
    let account = ProviderAccount {
        id: parse_id(row.get(0)?)?,
        secret_owner_id: secret_owner_id_from_text(row.get(7)?)?,
        provider_kind: row.get(1)?,
        protocol: parse_provider_protocol(&row.get::<_, String>(2)?)?,
        label: row.get(3)?,
        endpoint: row.get(4)?,
        enabled: row.get(5)?,
        streaming_enabled: row.get(13)?,
        allow_invalid_tls: row.get(14)?,
        api_key_ref: row
            .get::<_, Option<String>>(6)?
            .map(secret_ref_from_text)
            .transpose()?,
        secret_headers: serde_json::from_str::<Vec<SecretHeader>>(&secret_headers)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        config: decode_provider_config(&config).map_err(|_| rusqlite::Error::InvalidQuery)?,
        revision: to_revision(row.get(10)?)?,
        created_at: TimestampMillis::new(row.get(11)?),
        updated_at: TimestampMillis::new(row.get(12)?),
    };
    validate_provider_connection(&account).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(account)
}

fn model_error(error: rusqlite::Error) -> ModelRepositoryError {
    match error {
        rusqlite::Error::InvalidQuery => ModelRepositoryError::InvalidData {
            reason: "model error: a stored value is not recognised".to_owned(),
        },
        rusqlite::Error::SqliteFailure(code, _) if code.extended_code == 787 => {
            ModelRepositoryError::AccountMissing
        }
        rusqlite::Error::SqliteFailure(code, _) if matches!(code.extended_code, 1555 | 2067) => {
            ModelRepositoryError::AlreadyExists
        }
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            ModelRepositoryError::InvalidData {
                reason: "model error: a value failed validation".to_owned(),
            }
        }
        _ => ModelRepositoryError::Storage {
            reason: "model error: a stored value is not recognised".to_owned(),
        },
    }
}

fn validate_account(account: &ProviderAccount) -> Result<(), ModelRepositoryError> {
    if validate_provider_connection(account).is_err()
        || account.label.trim().is_empty()
        || account.revision.get() == 0
    {
        return Err(ModelRepositoryError::InvalidData {
            reason: "validate account: a value failed validation".to_owned(),
        });
    }
    Ok(())
}

fn validate_profile(profile: &ModelProfile) -> Result<(), ModelRepositoryError> {
    if profile.external_model_id.trim().is_empty()
        || profile.display_name.trim().is_empty()
        || profile.revision.get() == 0
        || profile.config.validate_parameters().is_err()
        || profile.config.capabilities.validate().is_err()
    {
        return Err(ModelRepositoryError::InvalidData {
            reason: "validate profile: a value failed validation".to_owned(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeleteFailurePoint {
    None,
    AfterProfilesDelete,
    AfterProfileDelete,
}

fn fail_delete_at(
    failure_point: DeleteFailurePoint,
    checkpoint: DeleteFailurePoint,
) -> Result<(), ModelRepositoryError> {
    if failure_point == checkpoint {
        return Err(ModelRepositoryError::Storage {
            reason: "fail delete at: stored data failed a consistency check".to_owned(),
        });
    }
    Ok(())
}

impl ProviderAccountRepository for Database {
    fn upsert(
        &self,
        account: ProviderAccount,
        expected_revision: Option<Revision>,
    ) -> Result<ProviderAccount, ModelRepositoryError> {
        validate_account(&account)?;
        let headers = serde_json::to_string(&account.secret_headers).map_err(|error| {
            ModelRepositoryError::InvalidData {
                reason: error.to_string(),
            }
        })?;
        let config =
            encode_versioned(&account.config, PROVIDER_CONFIG_FORMAT_VERSION).map_err(|error| {
                ModelRepositoryError::InvalidData {
                    reason: error.to_string(),
                }
            })?;
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let changed = if let Some(expected) = expected_revision {
            let stored = connection
                .query_row(
                    "SELECT secret_owner_id, revision FROM provider_accounts WHERE id=?1",
                    [account.id.to_string()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(model_error)?;
            let Some((stored_owner, stored_revision)) = stored else {
                return Err(ModelRepositoryError::StaleRevision);
            };
            if to_revision(stored_revision).map_err(model_error)? != expected {
                return Err(ModelRepositoryError::StaleRevision);
            }
            if secret_owner_id_from_text(stored_owner).map_err(model_error)?
                != account.secret_owner_id
            {
                return Err(ModelRepositoryError::InvalidData {
                    reason: "upsert: a value failed validation".to_owned(),
                });
            }
            let next = expected
                .next()
                .map_err(|error| ModelRepositoryError::Storage {
                    reason: error.to_string(),
                })?;
            connection.execute(
                "UPDATE provider_accounts SET provider_kind=?2, protocol=?3, label=?4, endpoint=?5, \
                 enabled=?6, api_key_secret_ref=?7, secret_headers_json=?8, config_json=?9, \
                 revision=?10, updated_at=?11, streaming_enabled=?13, allow_invalid_tls=?14 \
                 WHERE id=?1 AND revision=?12",
                params![account.id.to_string(), account.provider_kind, provider_protocol_name(account.protocol),
                    account.label, account.endpoint, account.enabled, account.api_key_ref.map(|v| v.to_string()),
                    headers, config, to_i64(next.get()).map_err(model_error)?, account.updated_at.get(),
                    to_i64(expected.get()).map_err(model_error)?, account.streaming_enabled,
                    account.allow_invalid_tls],
            ).map_err(model_error)?
        } else {
            insert_provider_account_row(&connection, &account)?
        };
        if changed == 0 {
            return Err(ModelRepositoryError::StaleRevision);
        }
        connection
            .query_row(
                "SELECT id, provider_kind, protocol, label, endpoint, enabled, api_key_secret_ref, \
                 secret_owner_id, secret_headers_json, config_json, revision, created_at, updated_at, \
                 streaming_enabled, allow_invalid_tls \
                 FROM provider_accounts WHERE id=?1",
                [account.id.to_string()],
                provider_from_row,
            )
            .optional()
            .map_err(model_error)?
            .ok_or(ModelRepositoryError::NotFound)
    }

    fn get(&self, id: ProviderAccountId) -> Result<Option<ProviderAccount>, ModelRepositoryError> {
        self.connection()
            .map_err(|error| ModelRepositoryError::Storage { reason: error.to_string() })?
            .query_row(
                "SELECT id, provider_kind, protocol, label, endpoint, enabled, api_key_secret_ref, \
                 secret_owner_id, secret_headers_json, config_json, revision, created_at, updated_at, \
                 streaming_enabled, allow_invalid_tls \
                 FROM provider_accounts WHERE id=?1",
                [id.to_string()],
                provider_from_row,
            )
            .optional()
            .map_err(model_error)
    }

    fn delete(&self, id: ProviderAccountId) -> Result<(), ModelRepositoryError> {
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let dependencies = connection
            .prepare("SELECT id FROM model_profiles WHERE provider_account_id=?1 ORDER BY id")
            .and_then(|mut statement| {
                statement
                    .query_map([id.to_string()], |row| parse_id(row.get(0)?))?
                    .collect::<rusqlite::Result<Vec<ModelProfileId>>>()
            })
            .map_err(model_error)?;
        if !dependencies.is_empty() {
            return Err(ModelRepositoryError::AccountInUse(dependencies));
        }
        let changed = connection
            .execute(
                "DELETE FROM provider_accounts WHERE id=?1",
                [id.to_string()],
            )
            .map_err(model_error)?;
        if changed == 0 {
            return Err(ModelRepositoryError::NotFound);
        }
        Ok(())
    }

    fn delete_with_profiles(&self, id: ProviderAccountId) -> Result<(), ModelRepositoryError> {
        self.delete_with_profiles_inner(id, DeleteFailurePoint::None)
    }
}

impl Database {
    fn delete_with_profiles_inner(
        &self,
        id: ProviderAccountId,
        failure_point: DeleteFailurePoint,
    ) -> Result<(), ModelRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(model_error)?;
        let ids = transaction
            .prepare(
                "SELECT id FROM model_profiles WHERE provider_account_id=?1 ORDER BY created_at,id",
            )
            .map_err(model_error)?
            .query_map([id.to_string()], |row| {
                parse_id::<ModelProfileId>(row.get(0)?)
            })
            .map_err(model_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(model_error)?;
        if sync_load_provider_account(&transaction, &id.to_string())?.is_none() {
            return Err(ModelRepositoryError::NotFound);
        }
        for model in ids {
            models::provider_control_adapter::delete_model_in(
                &transaction,
                model,
                now().map_err(model_error)?,
            )?;
        }
        fail_delete_at(failure_point, DeleteFailurePoint::AfterProfilesDelete)?;
        transaction
            .execute(
                "DELETE FROM provider_accounts WHERE id=?1",
                [id.to_string()],
            )
            .map_err(model_error)?;
        transaction.commit().map_err(model_error)
    }
}

fn model_from_row(row: &Row<'_>) -> rusqlite::Result<ModelProfile> {
    let config: String = row.get(5)?;
    Ok(ModelProfile {
        id: parse_id(row.get(0)?)?,
        provider_account_id: parse_id(row.get(1)?)?,
        external_model_id: row.get(2)?,
        display_name: row.get(3)?,
        kind: parse_model_kind(&row.get::<_, String>(4)?)?,
        config: decode_versioned(&config, MODEL_PROFILE_CONFIG_FORMAT_VERSION)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        revision: to_revision(row.get(6)?)?,
        created_at: TimestampMillis::new(row.get(7)?),
        updated_at: TimestampMillis::new(row.get(8)?),
    })
}

impl ModelProfileRepository for Database {
    fn upsert(
        &self,
        profile: ModelProfile,
        expected_revision: Option<Revision>,
    ) -> Result<ModelProfile, ModelRepositoryError> {
        validate_profile(&profile)?;
        let config = encode_versioned(&profile.config, MODEL_PROFILE_CONFIG_FORMAT_VERSION)
            .map_err(|error| ModelRepositoryError::InvalidData {
                reason: error.to_string(),
            })?;
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let changed = if let Some(expected) = expected_revision {
            let next = expected
                .next()
                .map_err(|error| ModelRepositoryError::Storage {
                    reason: error.to_string(),
                })?;
            connection.execute(
                "UPDATE model_profiles SET provider_account_id=?2, external_model_id=?3, display_name=?4, \
                 kind=?5, config_json=?6, revision=?7, updated_at=?8 WHERE id=?1 AND revision=?9",
                params![profile.id.to_string(), profile.provider_account_id.to_string(), profile.external_model_id,
                    profile.display_name, model_kind_name(profile.kind), config, to_i64(next.get()).map_err(model_error)?,
                    profile.updated_at.get(), to_i64(expected.get()).map_err(model_error)?],
            ).map_err(model_error)?
        } else {
            insert_model_profile_row(&connection, &profile)?
        };
        if changed == 0 {
            return Err(ModelRepositoryError::StaleRevision);
        }
        connection
            .query_row(
                "SELECT id, provider_account_id, external_model_id, display_name, kind, config_json, \
                 revision, created_at, updated_at FROM model_profiles WHERE id=?1",
                [profile.id.to_string()],
                model_from_row,
            )
            .optional()
            .map_err(model_error)?
            .ok_or(ModelRepositoryError::NotFound)
    }

    fn get(&self, id: ModelProfileId) -> Result<Option<ModelProfile>, ModelRepositoryError> {
        self.connection().map_err(|error| ModelRepositoryError::Storage {
            reason: error.to_string(),
        })?
            .query_row("SELECT id, provider_account_id, external_model_id, display_name, kind, config_json, \
                        revision, created_at, updated_at FROM model_profiles WHERE id=?1",
                       [id.to_string()], model_from_row).optional().map_err(model_error)
    }

    fn delete_and_clear_default(&self, id: ModelProfileId) -> Result<(), ModelRepositoryError> {
        self.delete_and_clear_default_inner(id, DeleteFailurePoint::None)
    }
}

impl Database {
    fn delete_and_clear_default_inner(
        &self,
        id: ModelProfileId,
        failure_point: DeleteFailurePoint,
    ) -> Result<(), ModelRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(model_error)?;
        models::provider_control_adapter::delete_model_in(
            &transaction,
            id,
            now().map_err(model_error)?,
        )?;
        fail_delete_at(failure_point, DeleteFailurePoint::AfterProfileDelete)?;
        transaction.commit().map_err(model_error)
    }
}

fn media_kind_name(value: MediaKind) -> &'static str {
    match value {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::Document => "document",
    }
}
fn blob_state_name(value: BlobState) -> &'static str {
    match value {
        BlobState::Staged => "staged",
        BlobState::Ready => "ready",
        BlobState::Quarantined => "quarantined",
        BlobState::Missing => "missing",
    }
}

pub(crate) fn insert_provider_account_row(
    connection: &Connection,
    account: &ProviderAccount,
) -> Result<usize, ModelRepositoryError> {
    validate_account(account)?;
    let headers = serde_json::to_string(&account.secret_headers).map_err(|error| {
        ModelRepositoryError::InvalidData {
            reason: error.to_string(),
        }
    })?;
    let config =
        encode_versioned(&account.config, PROVIDER_CONFIG_FORMAT_VERSION).map_err(|error| {
            ModelRepositoryError::InvalidData {
                reason: error.to_string(),
            }
        })?;
    connection.execute(
        "INSERT INTO provider_accounts (id, provider_kind, protocol, label, endpoint, enabled, \
         api_key_secret_ref, secret_owner_id, secret_headers_json, config_json, revision, created_at, updated_at, \
         streaming_enabled, allow_invalid_tls) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
        params![account.id.to_string(), account.provider_kind, provider_protocol_name(account.protocol),
            account.label, account.endpoint, account.enabled, account.api_key_ref.map(|v| v.to_string()),
            account.secret_owner_id.as_uuid().to_string(), headers, config,
            to_i64(account.revision.get()).map_err(model_error)?, account.created_at.get(),
            account.updated_at.get(), account.streaming_enabled, account.allow_invalid_tls],
    ).map_err(model_error)
}

pub(crate) fn insert_model_profile_row(
    connection: &Connection,
    profile: &ModelProfile,
) -> Result<usize, ModelRepositoryError> {
    validate_profile(profile)?;
    let config = encode_versioned(&profile.config, MODEL_PROFILE_CONFIG_FORMAT_VERSION).map_err(
        |error| ModelRepositoryError::InvalidData {
            reason: error.to_string(),
        },
    )?;
    connection.execute(
        "INSERT INTO model_profiles (id, provider_account_id, external_model_id, display_name, kind, \
         config_json, revision, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![profile.id.to_string(), profile.provider_account_id.to_string(), profile.external_model_id,
            profile.display_name, model_kind_name(profile.kind), config,
            to_i64(profile.revision.get()).map_err(model_error)?, profile.created_at.get(), profile.updated_at.get()],
    ).map_err(model_error)
}

const PROVIDER_ACCOUNT_COLUMNS: &str = "id, provider_kind, protocol, label, endpoint, enabled, \
     api_key_secret_ref, secret_owner_id, secret_headers_json, config_json, revision, created_at, \
     updated_at, streaming_enabled, allow_invalid_tls";
const MODEL_PROFILE_COLUMNS: &str = "id, provider_account_id, external_model_id, display_name, kind, \
     config_json, revision, created_at, updated_at";

pub(crate) fn sync_ids(connection: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(&format!("SELECT id FROM {table} ORDER BY id"))?
        .query_map([], |row| row.get(0))?
        .collect()
}

impl lettuce_models::ModelCatalog for Database {
    fn provider_accounts(&self) -> Result<Vec<ProviderAccount>, ModelRepositoryError> {
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let mut statement = connection
            .prepare(&format!(
                "SELECT {PROVIDER_ACCOUNT_COLUMNS} FROM provider_accounts ORDER BY created_at, id"
            ))
            .map_err(model_error)?;
        statement
            .query_map([], provider_from_row)
            .and_then(Iterator::collect)
            .map_err(model_error)
    }

    fn model_profiles(&self) -> Result<Vec<ModelProfile>, ModelRepositoryError> {
        let connection = self
            .connection()
            .map_err(|error| ModelRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        let mut statement = connection
            .prepare(&format!(
                "SELECT {MODEL_PROFILE_COLUMNS} FROM model_profiles ORDER BY created_at, id"
            ))
            .map_err(model_error)?;
        statement
            .query_map([], model_from_row)
            .and_then(Iterator::collect)
            .map_err(model_error)
    }
}

pub(crate) fn sync_load_provider_account(
    connection: &Connection,
    id: &str,
) -> Result<Option<ProviderAccount>, ModelRepositoryError> {
    connection
        .query_row(
            &format!("SELECT {PROVIDER_ACCOUNT_COLUMNS} FROM provider_accounts WHERE id=?1"),
            [id],
            provider_from_row,
        )
        .optional()
        .map_err(model_error)
}

/// Writes a synced provider account exactly, revision and timestamps included.
pub(crate) fn sync_upsert_provider_account(
    connection: &Connection,
    account: &ProviderAccount,
) -> Result<(), ModelRepositoryError> {
    validate_account(account)?;
    let Some(stored) = sync_load_provider_account(connection, &account.id.to_string())? else {
        insert_provider_account_row(connection, account)?;
        return Ok(());
    };
    if stored.secret_owner_id != account.secret_owner_id {
        return Err(ModelRepositoryError::InvalidData {
            reason: "sync upsert provider account: a value failed validation".to_owned(),
        });
    }
    let headers = serde_json::to_string(&account.secret_headers).map_err(|error| {
        ModelRepositoryError::InvalidData {
            reason: error.to_string(),
        }
    })?;
    let config =
        encode_versioned(&account.config, PROVIDER_CONFIG_FORMAT_VERSION).map_err(|error| {
            ModelRepositoryError::InvalidData {
                reason: error.to_string(),
            }
        })?;
    connection
        .execute(
            "UPDATE provider_accounts SET provider_kind=?2, protocol=?3, label=?4, endpoint=?5, \
         enabled=?6, api_key_secret_ref=?7, secret_headers_json=?8, config_json=?9, revision=?10, \
         created_at=?11, updated_at=?12, streaming_enabled=?13, allow_invalid_tls=?14 WHERE id=?1",
            params![
                account.id.to_string(),
                account.provider_kind,
                provider_protocol_name(account.protocol),
                account.label,
                account.endpoint,
                account.enabled,
                account.api_key_ref.map(|v| v.to_string()),
                headers,
                config,
                to_i64(account.revision.get()).map_err(model_error)?,
                account.created_at.get(),
                account.updated_at.get(),
                account.streaming_enabled,
                account.allow_invalid_tls
            ],
        )
        .map_err(model_error)?;
    Ok(())
}

/// Runs a synced delete in a savepoint; a foreign-key refusal (the row is
/// still referenced here) rolls it back and reports `false`.
fn sync_delete_unless_referenced(
    connection: &Connection,
    statements: &[(&str, &[&dyn rusqlite::ToSql])],
) -> Result<bool, ModelRepositoryError> {
    connection
        .execute_batch("SAVEPOINT sync_delete")
        .map_err(model_error)?;
    for (sql, params) in statements {
        match connection.execute(sql, *params) {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(code, message))
                if code.extended_code == 787
                    || (code.extended_code == 1811
                        && message.as_deref() == Some("FOREIGN KEY constraint failed")) =>
            {
                connection
                    .execute_batch("ROLLBACK TO sync_delete; RELEASE sync_delete")
                    .map_err(model_error)?;
                return Ok(false);
            }
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK TO sync_delete; RELEASE sync_delete");
                return Err(model_error(error));
            }
        }
    }
    connection
        .execute_batch("RELEASE sync_delete")
        .map_err(model_error)?;
    Ok(true)
}

/// Deletes a synced provider account unless something here still uses it.
pub(crate) fn sync_delete_provider_account(
    connection: &Connection,
    id: &str,
) -> Result<bool, ModelRepositoryError> {
    sync_delete_unless_referenced(
        connection,
        &[("DELETE FROM provider_accounts WHERE id=?1", &[&id])],
    )
}

pub(crate) fn sync_load_model_profile(
    connection: &Connection,
    id: &str,
) -> Result<Option<ModelProfile>, ModelRepositoryError> {
    connection
        .query_row(
            &format!("SELECT {MODEL_PROFILE_COLUMNS} FROM model_profiles WHERE id=?1"),
            [id],
            model_from_row,
        )
        .optional()
        .map_err(model_error)
}

fn runs_locally(
    connection: &Connection,
    profile: &ModelProfile,
) -> Result<bool, ModelRepositoryError> {
    Ok(
        sync_load_provider_account(connection, &profile.provider_account_id.to_string())?
            .is_some_and(|account| {
                matches!(
                    account.protocol,
                    ProviderProtocol::LlamaCpp | ProviderProtocol::StableDiffusion
                )
            }),
    )
}

/// A model profile as sync exchanges it. The files a local runtime loads
/// (the model, projector, draft model, encoders, VAE and LoRAs) and the
/// installed runtime build are device-local and never travel, so the other
/// device shows the model with its file still to pick.
pub(crate) fn sync_exchanged_model_profile(
    connection: &Connection,
    mut profile: ModelProfile,
) -> Result<ModelProfile, ModelRepositoryError> {
    if !runs_locally(connection, &profile)? {
        return Ok(profile);
    }
    lettuce_models::UNPICKED_LOCAL_MODEL_FILE.clone_into(&mut profile.external_model_id);
    let llama = &mut profile.config.llama_cpp;
    llama.mmproj_path = None;
    llama.mtp_model_path = None;
    llama.dflash_model_path = None;
    let diffusion = &mut profile.config.stable_diffusion;
    diffusion.base_loras = None;
    let binding = &mut diffusion.cpp;
    binding.text_encoder_path = None;
    binding.vae_path = None;
    binding.vision_encoder_path = None;
    binding.runtime_release = None;
    binding.runtime_asset = None;
    binding.runtime_backend = None;
    Ok(profile)
}

fn keep_device_paths(incoming: &mut ModelProfile, local: &ModelProfile) {
    incoming
        .external_model_id
        .clone_from(&local.external_model_id);
    let (llama, local_llama) = (&mut incoming.config.llama_cpp, &local.config.llama_cpp);
    llama.mmproj_path.clone_from(&local_llama.mmproj_path);
    llama.mtp_model_path.clone_from(&local_llama.mtp_model_path);
    llama
        .dflash_model_path
        .clone_from(&local_llama.dflash_model_path);
    let (diffusion, local_diffusion) = (
        &mut incoming.config.stable_diffusion,
        &local.config.stable_diffusion,
    );
    diffusion.base_loras.clone_from(&local_diffusion.base_loras);
    let (binding, local_binding) = (&mut diffusion.cpp, &local_diffusion.cpp);
    binding
        .text_encoder_path
        .clone_from(&local_binding.text_encoder_path);
    binding.vae_path.clone_from(&local_binding.vae_path);
    binding
        .vision_encoder_path
        .clone_from(&local_binding.vision_encoder_path);
    binding
        .runtime_release
        .clone_from(&local_binding.runtime_release);
    binding
        .runtime_asset
        .clone_from(&local_binding.runtime_asset);
    binding
        .runtime_backend
        .clone_from(&local_binding.runtime_backend);
}

/// Writes a synced model profile exactly; its provider account must exist.
pub(crate) fn sync_upsert_model_profile(
    connection: &Connection,
    profile: &ModelProfile,
) -> Result<(), ModelRepositoryError> {
    validate_profile(profile)?;
    if sync_load_provider_account(connection, &profile.provider_account_id.to_string())?.is_none() {
        return Err(ModelRepositoryError::AccountMissing);
    }
    let Some(local) = sync_load_model_profile(connection, &profile.id.to_string())? else {
        insert_model_profile_row(connection, profile)?;
        return Ok(());
    };
    let mut kept;
    let profile = if runs_locally(connection, profile)? && runs_locally(connection, &local)? {
        kept = profile.clone();
        keep_device_paths(&mut kept, &local);
        &kept
    } else {
        profile
    };
    let config = encode_versioned(&profile.config, MODEL_PROFILE_CONFIG_FORMAT_VERSION).map_err(
        |error| ModelRepositoryError::InvalidData {
            reason: error.to_string(),
        },
    )?;
    connection.execute(
        "UPDATE model_profiles SET provider_account_id=?2, external_model_id=?3, display_name=?4, \
         kind=?5, config_json=?6, revision=?7, created_at=?8, updated_at=?9 WHERE id=?1",
        params![profile.id.to_string(), profile.provider_account_id.to_string(), profile.external_model_id,
            profile.display_name, model_kind_name(profile.kind), config,
            to_i64(profile.revision.get()).map_err(model_error)?, profile.created_at.get(),
            profile.updated_at.get()],
    ).map_err(model_error)?;
    Ok(())
}

/// Deletes a synced model profile like `delete_and_clear_default`: app
/// defaults pointing at it are cleared, and the delete is refused (nothing
/// changes) while anything else here still references it.
pub(crate) fn sync_delete_model_profile(
    connection: &Connection,
    id: &str,
    now: TimestampMillis,
) -> Result<bool, ModelRepositoryError> {
    let id = id
        .parse()
        .map_err(|error| ModelRepositoryError::InvalidData {
            reason: format!("{error}"),
        })?;
    connection
        .execute_batch("SAVEPOINT sync_model_delete")
        .map_err(model_error)?;
    match models::provider_control_adapter::delete_model_in(connection, id, now) {
        Ok(_) => {
            connection
                .execute_batch("RELEASE sync_model_delete")
                .map_err(model_error)?;
            Ok(true)
        }
        Err(error) => {
            connection
                .execute_batch("ROLLBACK TO sync_model_delete; RELEASE sync_model_delete")
                .map_err(model_error)?;
            match error {
                ModelRepositoryError::NotFound => Ok(true),
                ModelRepositoryError::InUse(_) => Ok(false),
                error => Err(error),
            }
        }
    }
}

pub(crate) fn insert_media_blob_row(
    connection: &Connection,
    blob: &MediaBlob,
) -> Result<(), MediaBlobRepositoryError> {
    connection
        .execute(
            "INSERT INTO media_blobs (id, content_hash, kind, mime_type, byte_size, width, height, duration_ms, validation_version, state, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                blob.id.to_string(),
                blob.content_hash.as_str(),
                media_kind_name(blob.kind),
                blob.mime_type,
                to_i64(blob.byte_size).map_err(media_error)?,
                blob.width.map(i64::from),
                blob.height.map(i64::from),
                blob.duration_ms
                    .map(to_i64)
                    .transpose()
                    .map_err(media_error)?,
                i64::from(blob.validation_version),
                blob_state_name(blob.state),
                blob.created_at.get(),
                blob.updated_at.get()
            ],
        )
        .map_err(media_error)?;
    Ok(())
}

pub(crate) fn insert_media_asset_row(
    connection: &Connection,
    asset: &MediaAsset,
) -> Result<(), MediaAssetRepositoryError> {
    let (retention, expires_at) = retention_values(asset.retention);
    let provenance = serde_json::to_string(&asset.provenance).map_err(|error| {
        tracing::warn!(%error, "insert media asset row failed");
        MediaAssetRepositoryError::InvalidData {
            reason: "insert media asset row: a value could not be read or converted",
        }
    })?;
    connection
        .execute(
            "INSERT INTO media_assets (id, blob_id, blob_kind, kind, origin, retention, expires_at, provenance_json, revision, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                asset.id.to_string(),
                asset.blob_id.to_string(),
                media_kind_name(asset.kind.blob_kind()),
                asset_kind_name(asset.kind),
                asset_origin_name(asset.origin),
                retention,
                expires_at,
                provenance,
                to_i64(asset.revision.get()).map_err(asset_error)?,
                asset.created_at.get(),
                asset.updated_at.get(),
            ],
        )
        .map_err(asset_error)?;
    Ok(())
}

pub(crate) const MEDIA_BLOB_COLUMNS: &str = "id, content_hash, kind, mime_type, byte_size, width, height, duration_ms, validation_version, state, created_at, updated_at";

pub(crate) fn media_from_row(row: &Row<'_>) -> rusqlite::Result<MediaBlob> {
    let kind = match row.get::<_, String>(2)?.as_str() {
        "image" => MediaKind::Image,
        "audio" => MediaKind::Audio,
        "video" => MediaKind::Video,
        "document" => MediaKind::Document,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let state = match row.get::<_, String>(9)?.as_str() {
        "staged" => BlobState::Staged,
        "ready" => BlobState::Ready,
        "quarantined" => BlobState::Quarantined,
        "missing" => BlobState::Missing,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let blob = MediaBlob {
        id: parse_id(row.get(0)?)?,
        content_hash: row
            .get::<_, String>(1)?
            .parse()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        kind,
        mime_type: row.get(3)?,
        byte_size: to_u64(row.get(4)?)?,
        width: row
            .get::<_, Option<i64>>(5)?
            .map(u32::try_from)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        height: row
            .get::<_, Option<i64>>(6)?
            .map(u32::try_from)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        duration_ms: row
            .get::<_, Option<i64>>(7)?
            .map(u64::try_from)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        validation_version: u32::try_from(row.get::<_, i64>(8)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        state,
        created_at: TimestampMillis::new(row.get(10)?),
        updated_at: TimestampMillis::new(row.get(11)?),
    };
    blob.validate().map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(blob)
}
fn media_error(error: rusqlite::Error) -> MediaBlobRepositoryError {
    match error {
        rusqlite::Error::InvalidQuery => MediaBlobRepositoryError::InvalidData {
            reason: "media error: a stored value is not recognised",
        },
        _ => MediaBlobRepositoryError::Storage {
            reason: "media error: a stored value is not recognised",
        },
    }
}

pub(crate) fn register_media_blob_in(
    connection: &Connection,
    blob: MediaBlob,
) -> Result<MediaBlob, MediaBlobRepositoryError> {
    if blob.state != BlobState::Staged {
        return Err(MediaBlobRepositoryError::InvalidState {
            reason: "register media blob in: a value failed validation",
        });
    }
    blob.validate().map_err(|error| {
        tracing::warn!(%error, "register media blob in failed");
        MediaBlobRepositoryError::InvalidData {
            reason: "register media blob in: a value could not be read or converted",
        }
    })?;
    let by_id = connection
        .query_row(
            &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
            [blob.id.to_string()],
            media_from_row,
        )
        .optional()
        .map_err(media_error)?;
    let by_hash = connection
        .query_row(
            &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE content_hash=?1"),
            [blob.content_hash.as_str()],
            media_from_row,
        )
        .optional()
        .map_err(media_error)?;

    if let Some(existing) = by_hash {
        if existing.content_hash != blob.content_hash
            || existing.kind != blob.kind
            || existing.mime_type != blob.mime_type
            || existing.byte_size != blob.byte_size
            || existing.width != blob.width
            || existing.height != blob.height
            || existing.duration_ms != blob.duration_ms
            || existing.validation_version != blob.validation_version
        {
            return Err(MediaBlobRepositoryError::InvalidData {
                reason: "register media blob in: a value failed validation",
            });
        }
        if let Some(existing_by_id) = by_id
            && existing_by_id.content_hash != existing.content_hash
        {
            return Err(MediaBlobRepositoryError::InvalidData {
                reason: "register media blob in: a value failed validation",
            });
        }
        return Ok(existing);
    }

    if by_id.is_some() {
        return Err(MediaBlobRepositoryError::InvalidData {
            reason: "register media blob in: a value failed validation",
        });
    }

    insert_media_blob_row(connection, &blob)?;
    let stored = connection
        .query_row(
            &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
            [blob.id.to_string()],
            media_from_row,
        )
        .map_err(media_error)?;
    Ok(stored)
}

impl MediaBlobRepository for Database {
    fn register(&self, blob: MediaBlob) -> Result<MediaBlob, MediaBlobRepositoryError> {
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "register failed");
            MediaBlobRepositoryError::Storage {
                reason: "register: a storage step failed",
            }
        })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(media_error)?;
        let stored = register_media_blob_in(&transaction, blob)?;
        transaction.commit().map_err(media_error)?;
        Ok(stored)
    }
    fn finalize_staged_to_ready(
        &self,
        id: MediaBlobId,
        updated_at: TimestampMillis,
    ) -> Result<MediaBlob, MediaBlobRepositoryError> {
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "finalize staged to ready failed");
            MediaBlobRepositoryError::Storage {
                reason: "finalize staged to ready: a storage step failed",
            }
        })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(media_error)?;
        let current = transaction
            .query_row(
                &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
                [id.to_string()],
                media_from_row,
            )
            .optional()
            .map_err(media_error)?
            .ok_or(MediaBlobRepositoryError::NotFound)?;
        if current.state == BlobState::Ready {
            return Ok(current);
        }
        if current.state != BlobState::Staged {
            return Err(MediaBlobRepositoryError::InvalidState {
                reason: "finalize staged to ready: a value failed validation",
            });
        }
        transaction
            .execute(
                "UPDATE media_blobs SET state='ready', updated_at=?2 WHERE id=?1 AND state='staged'",
                params![id.to_string(), updated_at.get()],
            )
            .map_err(media_error)?;
        let finalized = transaction
            .query_row(
                &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
                [id.to_string()],
                media_from_row,
            )
            .map_err(media_error)?;
        transaction.commit().map_err(media_error)?;
        Ok(finalized)
    }
    fn restore_missing_to_ready(
        &self,
        id: MediaBlobId,
        updated_at: TimestampMillis,
    ) -> Result<MediaBlob, MediaBlobRepositoryError> {
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "restore missing to ready failed");
            MediaBlobRepositoryError::Storage {
                reason: "restore missing to ready: a storage step failed",
            }
        })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(media_error)?;
        let current = transaction
            .query_row(
                &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
                [id.to_string()],
                media_from_row,
            )
            .optional()
            .map_err(media_error)?
            .ok_or(MediaBlobRepositoryError::NotFound)?;
        match current.state {
            BlobState::Ready => return Ok(current),
            BlobState::Missing => {}
            _ => {
                return Err(MediaBlobRepositoryError::InvalidState {
                    reason: "restore missing to ready: a stored value is not recognised",
                });
            }
        }
        transaction
            .execute(
                "UPDATE media_blobs SET state='ready', updated_at=?2 WHERE id=?1 AND state='missing'",
                params![id.to_string(), updated_at.get()],
            )
            .map_err(media_error)?;
        let restored = transaction
            .query_row(
                &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
                [id.to_string()],
                media_from_row,
            )
            .map_err(media_error)?;
        transaction.commit().map_err(media_error)?;
        Ok(restored)
    }
    fn get(&self, id: MediaBlobId) -> Result<Option<MediaBlob>, MediaBlobRepositoryError> {
        self.connection()
            .map_err(|error| {
                tracing::warn!(%error, "get failed");
                MediaBlobRepositoryError::Storage {
                    reason: "get: a storage step failed",
                }
            })?
            .query_row(
                &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
                [id.to_string()],
                media_from_row,
            )
            .optional()
            .map_err(media_error)
    }
    fn find_by_hash(
        &self,
        hash: &ContentHash,
    ) -> Result<Option<MediaBlob>, MediaBlobRepositoryError> {
        self.connection()
            .map_err(|error| {
                tracing::warn!(%error, "find by hash failed");
                MediaBlobRepositoryError::Storage {
                    reason: "find by hash: a storage step failed",
                }
            })?
            .query_row(
                &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE content_hash=?1"),
                [hash.as_str()],
                media_from_row,
            )
            .optional()
            .map_err(media_error)
    }
}

const MEDIA_ASSET_COLUMNS: &str = "id, blob_id, blob_kind, kind, origin, retention, expires_at, provenance_json, revision, created_at, updated_at";
const ASSET_CURSOR_FORMAT_VERSION: u32 = 1;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryCursor {
    format_version: u32,
    updated_at: i64,
    id: String,
}

fn asset_kind_name(value: AssetKind) -> &'static str {
    match value {
        AssetKind::AvatarOriginal => "avatar_original",
        AssetKind::BackgroundImage => "background_image",
        AssetKind::Illustration => "illustration",
        AssetKind::LorebookIcon => "lorebook_icon",
        AssetKind::MessageImage => "message_image",
        AssetKind::MessageAudio => "message_audio",
        AssetKind::GeneratedImage => "generated_image",
        AssetKind::SynthesizedSpeech => "synthesized_speech",
        AssetKind::OtherImage => "other_image",
        AssetKind::OtherAudio => "other_audio",
        AssetKind::SourceDocument => "source_document",
    }
}

fn asset_kind_from_name(value: &str) -> Option<AssetKind> {
    Some(match value {
        "avatar_original" => AssetKind::AvatarOriginal,
        "background_image" => AssetKind::BackgroundImage,
        "illustration" => AssetKind::Illustration,
        "lorebook_icon" => AssetKind::LorebookIcon,
        "message_image" => AssetKind::MessageImage,
        "message_audio" => AssetKind::MessageAudio,
        "generated_image" => AssetKind::GeneratedImage,
        "synthesized_speech" => AssetKind::SynthesizedSpeech,
        "other_image" => AssetKind::OtherImage,
        "other_audio" => AssetKind::OtherAudio,
        "source_document" => AssetKind::SourceDocument,
        _ => return None,
    })
}

fn asset_origin_name(value: AssetOrigin) -> &'static str {
    match value {
        AssetOrigin::Upload => "upload",
        AssetOrigin::Import => "import",
        AssetOrigin::RemoteFetch => "remote_fetch",
        AssetOrigin::Generated => "generated",
        AssetOrigin::Synthesized => "synthesized",
        AssetOrigin::Legacy => "legacy",
    }
}

fn asset_origin_from_name(value: &str) -> Option<AssetOrigin> {
    Some(match value {
        "upload" => AssetOrigin::Upload,
        "import" => AssetOrigin::Import,
        "remote_fetch" => AssetOrigin::RemoteFetch,
        "generated" => AssetOrigin::Generated,
        "synthesized" => AssetOrigin::Synthesized,
        "legacy" => AssetOrigin::Legacy,
        _ => return None,
    })
}

fn retention_values(value: RetentionClass) -> (&'static str, Option<i64>) {
    match value {
        RetentionClass::Persistent => ("persistent", None),
        RetentionClass::Library => ("library", None),
        RetentionClass::Temporary { expires_at } => ("temporary", Some(expires_at.get())),
    }
}

fn retention_from_values(name: &str, expires_at: Option<i64>) -> Option<RetentionClass> {
    match (name, expires_at) {
        ("persistent", None) => Some(RetentionClass::Persistent),
        ("library", None) => Some(RetentionClass::Library),
        ("temporary", Some(expires_at)) => Some(RetentionClass::Temporary {
            expires_at: TimestampMillis::new(expires_at),
        }),
        _ => None,
    }
}

fn asset_from_row(row: &Row<'_>) -> rusqlite::Result<MediaAsset> {
    let blob_kind = match row.get::<_, String>(2)?.as_str() {
        "image" => MediaKind::Image,
        "audio" => MediaKind::Audio,
        "document" => MediaKind::Document,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let kind = asset_kind_from_name(row.get::<_, String>(3)?.as_str())
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let origin = asset_origin_from_name(row.get::<_, String>(4)?.as_str())
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let retention = retention_from_values(
        row.get::<_, String>(5)?.as_str(),
        row.get::<_, Option<i64>>(6)?,
    )
    .ok_or(rusqlite::Error::InvalidQuery)?;
    let provenance = serde_json::from_str(row.get::<_, String>(7)?.as_str())
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let asset = MediaAsset::new(
        parse_id(row.get(0)?)?,
        parse_id(row.get(1)?)?,
        kind,
        origin,
        retention,
        provenance,
        to_revision(row.get(8)?)?,
        TimestampMillis::new(row.get(9)?),
        TimestampMillis::new(row.get(10)?),
    )
    .map_err(|_| rusqlite::Error::InvalidQuery)?;
    asset
        .validate_for_blob_kind(blob_kind)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(asset)
}

fn asset_error(error: rusqlite::Error) -> MediaAssetRepositoryError {
    match error {
        rusqlite::Error::InvalidQuery => MediaAssetRepositoryError::InvalidData {
            reason: "asset error: a stored value is not recognised",
        },
        _ => MediaAssetRepositoryError::Storage {
            reason: "asset error: a stored value is not recognised",
        },
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

pub(crate) fn hex_decode(value: &str) -> Result<Vec<u8>, ()> {
    if value.is_empty() || !value.len().is_multiple_of(2) {
        return Err(());
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16).ok_or(())?;
            let low = (pair[1] as char).to_digit(16).ok_or(())?;
            Ok(((high << 4) | low) as u8)
        })
        .collect()
}

fn encode_library_cursor(asset: &MediaAsset) -> Result<String, MediaAssetRepositoryError> {
    let cursor = LibraryCursor {
        format_version: ASSET_CURSOR_FORMAT_VERSION,
        updated_at: asset.updated_at.get(),
        id: asset.id.to_string(),
    };
    serde_json::to_vec(&cursor)
        .map(|value| hex_encode(&value))
        .map_err(|error| {
            tracing::warn!(%error, "encode library cursor failed");
            MediaAssetRepositoryError::InvalidData {
                reason: "encode library cursor: a value could not be read or converted",
            }
        })
}

fn decode_library_cursor(
    value: Option<&str>,
) -> Result<Option<(i64, AssetId)>, MediaAssetRepositoryError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let bytes = hex_decode(value).map_err(|error| {
        tracing::warn!(?error, "decode library cursor failed");
        MediaAssetRepositoryError::InvalidData {
            reason: "decode library cursor: a value could not be read or converted",
        }
    })?;
    let cursor: LibraryCursor = serde_json::from_slice(&bytes).map_err(|error| {
        tracing::warn!(%error, "decode library cursor failed");
        MediaAssetRepositoryError::InvalidData {
            reason: "decode library cursor: a value could not be read or converted",
        }
    })?;
    if cursor.format_version != ASSET_CURSOR_FORMAT_VERSION {
        return Err(MediaAssetRepositoryError::InvalidData {
            reason: "decode library cursor: a value failed validation",
        });
    }
    let id = cursor.id.parse().map_err(|error| {
        tracing::warn!(%error, "decode library cursor failed");
        MediaAssetRepositoryError::InvalidData {
            reason: "decode library cursor: a value could not be read or converted",
        }
    })?;
    Ok(Some((cursor.updated_at, id)))
}

pub(crate) fn load_asset_with_blob(
    connection: &Connection,
    id: AssetId,
) -> Result<Option<MediaAsset>, rusqlite::Error> {
    let asset = connection
        .query_row(
            &format!("SELECT {MEDIA_ASSET_COLUMNS} FROM media_assets WHERE id=?1"),
            [id.to_string()],
            asset_from_row,
        )
        .optional()?;
    let Some(asset) = asset else {
        return Ok(None);
    };
    let blob = connection
        .query_row(
            &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
            [asset.blob_id.to_string()],
            media_from_row,
        )
        .optional()?
        .ok_or(rusqlite::Error::InvalidQuery)?;
    if blob.kind != asset.kind.blob_kind() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(Some(asset))
}

pub(crate) fn create_media_asset_in(
    connection: &Connection,
    asset: MediaAsset,
) -> Result<MediaAsset, MediaAssetRepositoryError> {
    asset.validate().map_err(|error| {
        tracing::warn!(%error, "create media asset in failed");
        MediaAssetRepositoryError::InvalidData {
            reason: "create media asset in: a value could not be read or converted",
        }
    })?;
    let blob = connection
        .query_row(
            &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE id=?1"),
            [asset.blob_id.to_string()],
            media_from_row,
        )
        .optional()
        .map_err(asset_error)?;
    let Some(blob) = blob else {
        return Err(MediaAssetRepositoryError::BlobMissing);
    };
    if blob.state != BlobState::Ready {
        return Err(MediaAssetRepositoryError::BlobNotReady);
    }
    if blob.kind != asset.kind.blob_kind() {
        return Err(MediaAssetRepositoryError::InvalidData {
            reason: "create media asset in: a value failed validation",
        });
    }
    if load_asset_with_blob(connection, asset.id)
        .map_err(asset_error)?
        .is_some()
    {
        return Err(MediaAssetRepositoryError::AlreadyExists);
    }
    insert_media_asset_row(connection, &asset)?;
    let stored = load_asset_with_blob(connection, asset.id)
        .map_err(asset_error)?
        .ok_or(MediaAssetRepositoryError::InvalidData {
            reason: "create media asset in: a required value is missing",
        })?;
    Ok(stored)
}

impl MediaAssetRepository for Database {
    fn create(&self, asset: MediaAsset) -> Result<MediaAsset, MediaAssetRepositoryError> {
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "create failed");
            MediaAssetRepositoryError::Storage {
                reason: "create: a storage step failed",
            }
        })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(asset_error)?;
        let stored = create_media_asset_in(&transaction, asset)?;
        transaction.commit().map_err(asset_error)?;
        Ok(stored)
    }

    fn get(&self, id: AssetId) -> Result<Option<MediaAsset>, MediaAssetRepositoryError> {
        self.connection()
            .map_err(|error| {
                tracing::warn!(%error, "get failed");
                MediaAssetRepositoryError::Storage {
                    reason: "get: a storage step failed",
                }
            })
            .and_then(|connection| load_asset_with_blob(&connection, id).map_err(asset_error))
    }

    fn update_retention(
        &self,
        id: AssetId,
        expected_revision: Revision,
        retention_value: RetentionClass,
        updated_at: TimestampMillis,
    ) -> Result<MediaAsset, MediaAssetRepositoryError> {
        let (retention, expires_at) = retention_values(retention_value);
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "update retention failed");
            MediaAssetRepositoryError::Storage {
                reason: "update retention: a storage step failed",
            }
        })?;
        let transaction = connection.transaction().map_err(asset_error)?;
        let current = load_asset_with_blob(&transaction, id)
            .map_err(asset_error)?
            .ok_or(MediaAssetRepositoryError::NotFound)?;
        if current.revision != expected_revision {
            return Err(MediaAssetRepositoryError::StaleRevision);
        }
        let next_revision = current.next_revision().map_err(|error| {
            tracing::warn!(%error, "update retention failed");
            MediaAssetRepositoryError::InvalidData {
                reason: "update retention: a value could not be read or converted",
            }
        })?;
        let changed = transaction
            .execute(
                "UPDATE media_assets SET retention=?2, expires_at=?3, revision=?4, updated_at=?5 WHERE id=?1 AND revision=?6",
                params![
                    id.to_string(),
                    retention,
                    expires_at,
                    to_i64(next_revision.get()).map_err(asset_error)?,
                    updated_at.get(),
                    to_i64(expected_revision.get()).map_err(asset_error)?,
                ],
            )
            .map_err(asset_error)?;
        if changed != 1 {
            return Err(MediaAssetRepositoryError::StaleRevision);
        }
        let stored = load_asset_with_blob(&transaction, id)
            .map_err(asset_error)?
            .ok_or(MediaAssetRepositoryError::InvalidData {
                reason: "update retention: a required value is missing",
            })?;
        transaction.commit().map_err(asset_error)?;
        Ok(stored)
    }

    fn list_library(
        &self,
        request: PageRequest,
    ) -> Result<Page<MediaAsset>, MediaAssetRepositoryError> {
        let cursor = decode_library_cursor(request.cursor.as_deref())?;
        let limit = usize::from(request.limit.get()).max(1);
        let connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "list library failed");
            MediaAssetRepositoryError::Storage {
                reason: "list library: a storage step failed",
            }
        })?;
        let mut ids = Vec::with_capacity(limit + 1);
        let mut statement = connection
            .prepare(
                "SELECT id FROM media_assets WHERE retention='library' AND (?1 IS NULL OR updated_at < ?1 OR (updated_at = ?1 AND id > ?2)) ORDER BY updated_at DESC, id ASC LIMIT ?3",
            )
            .map_err(asset_error)?;
        let (cursor_time, cursor_id) = cursor
            .map(|(time, id)| (Some(time), Some(id.to_string())))
            .unwrap_or((None, None));
        let rows = statement
            .query_map(
                params![
                    cursor_time,
                    cursor_id,
                    i64::try_from(limit + 1).unwrap_or(i64::MAX)
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(asset_error)?;
        for row in rows {
            ids.push(row.map_err(asset_error)?.parse().map_err(|error| {
                tracing::warn!(%error, "list library failed");
                MediaAssetRepositoryError::InvalidData {
                    reason: "list library: a value could not be read or converted",
                }
            })?);
        }
        drop(statement);

        let has_more = ids.len() > limit;
        if has_more {
            ids.truncate(limit);
        }
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            let asset = load_asset_with_blob(&connection, id)
                .map_err(asset_error)?
                .ok_or(MediaAssetRepositoryError::InvalidData {
                    reason: "list library: a required value is missing",
                })?;
            if asset.retention != RetentionClass::Library {
                return Err(MediaAssetRepositoryError::InvalidData {
                    reason: "list library: a value failed validation",
                });
            }
            items.push(asset);
        }
        let next_cursor = if has_more {
            items.last().map(encode_library_cursor).transpose()?
        } else {
            None
        };
        Ok(Page { items, next_cursor })
    }
}

impl MediaSyncRepository for Database {
    fn pending_media(
        &self,
        after: Option<AssetId>,
    ) -> Result<Vec<lettuce_sync::CanonicalMediaAsset>, MediaSyncError> {
        let connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "pending media failed");
            MediaSyncError::Storage {
                reason: "pending media: a storage step failed",
            }
        })?;
        let mut statement = connection
            .prepare(
                "SELECT change.payload_bytes
                 FROM sync_deferred_changes deferred
                 JOIN sync_changes change ON change.change_id = deferred.change_id
                 WHERE deferred.entity_kind = 'media_asset'
                   AND change.payload_schema = ?1 AND change.payload_version = ?2
                   AND (?3 IS NULL OR deferred.entity_id > ?3)
                 ORDER BY deferred.entity_id LIMIT ?4",
            )
            .map_err(|error| {
                tracing::warn!(%error, "pending media failed");
                MediaSyncError::Storage {
                    reason: "pending media: a storage step failed",
                }
            })?;
        let rows = statement
            .query_map(
                params![
                    lettuce_sync::MEDIA_ASSET_SYNC_SCHEMA,
                    i64::from(lettuce_sync::MEDIA_ASSET_SYNC_VERSION),
                    after.map(|id| id.to_string()),
                    i64::try_from(lettuce_sync::MAX_SYNC_MEDIA_ASSETS).map_err(|error| {
                        tracing::warn!(%error, "pending media failed");
                        MediaSyncError::Storage {
                            reason: "pending media: a storage step failed",
                        }
                    })?
                ],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(|error| {
                tracing::warn!(%error, "pending media failed");
                MediaSyncError::Storage {
                    reason: "pending media: a storage step failed",
                }
            })?;
        let mut assets = Vec::new();
        for row in rows {
            let asset: lettuce_sync::CanonicalMediaAsset =
                serde_json::from_slice(&row.map_err(|error| {
                    tracing::warn!(%error, "pending media failed");
                    MediaSyncError::Storage {
                        reason: "pending media: a storage step failed",
                    }
                })?)
                .map_err(|error| {
                    tracing::warn!(%error, "pending media failed");
                    MediaSyncError::Storage {
                        reason: "pending media: a storage step failed",
                    }
                })?;
            asset.validate().map_err(|error| {
                tracing::warn!(%error, "pending media failed");
                MediaSyncError::Storage {
                    reason: "pending media: a storage step failed",
                }
            })?;
            assets.push(asset);
        }
        assets.sort_by_key(|value| value.asset.id);
        for pair in assets.windows(2) {
            if pair[0].asset.id == pair[1].asset.id && pair[0] != pair[1] {
                return Err(MediaSyncError::Storage {
                    reason: "pending media: stored data failed a consistency check",
                });
            }
        }
        assets.dedup_by_key(|value| value.asset.id);
        Ok(assets)
    }

    fn keep_unavailable_media(
        &self,
        value: &lettuce_sync::CanonicalMediaAsset,
    ) -> Result<(), MediaSyncError> {
        fn storage(error: impl std::fmt::Debug) -> MediaSyncError {
            tracing::warn!(?error, "keep unavailable media failed");
            MediaSyncError::Storage {
                reason: "keep unavailable media: a storage step failed",
            }
        }
        if value.blob.kind == MediaKind::Document {
            return Ok(());
        }
        let mut connection = self.connection().map_err(storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        if load_asset_with_blob(&transaction, value.asset.id)
            .map_err(storage)?
            .is_some()
        {
            return Ok(());
        }
        let known = transaction
            .query_row(
                &format!("SELECT {MEDIA_BLOB_COLUMNS} FROM media_blobs WHERE content_hash = ?1"),
                [value.blob.content_hash.as_str()],
                media_from_row,
            )
            .optional()
            .map_err(storage)?;
        let mark = |id: MediaBlobId, state: BlobState| {
            transaction
                .execute(
                    "UPDATE media_blobs SET state = ?2 WHERE id = ?1",
                    params![id.to_string(), blob_state_name(state)],
                )
                .map_err(storage)
        };
        let mut asset = value.asset.clone();
        match known {
            Some(blob) if blob.state == BlobState::Missing => {
                asset.blob_id = blob.id;
                mark(blob.id, BlobState::Ready)?;
            }
            Some(_) => return Ok(()),
            None => insert_media_blob_row(&transaction, &value.blob).map_err(storage)?,
        }
        insert_media_asset_row(&transaction, &asset).map_err(storage)?;
        mark(asset.blob_id, BlobState::Missing)?;
        transaction.commit().map_err(storage)
    }

    fn retry_deferred_changes(&self, now: TimestampMillis) -> Result<usize, MediaSyncError> {
        let mut connection = self.connection().map_err(|error| {
            tracing::warn!(%error, "retry deferred changes failed");
            MediaSyncError::Storage {
                reason: "retry deferred changes: a storage step failed",
            }
        })?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                tracing::warn!(%error, "retry deferred changes failed");
                MediaSyncError::Storage {
                    reason: "retry deferred changes: a storage step failed",
                }
            })?;
        let settled = crate::sync::sync_adapter::retry_deferred_changes_in(&transaction, now)
            .map_err(|error| {
                tracing::warn!(?error, "retry deferred changes failed");
                MediaSyncError::Storage {
                    reason: "retry deferred changes: a storage step failed",
                }
            })?;
        transaction.commit().map_err(|error| {
            tracing::warn!(%error, "retry deferred changes failed");
            MediaSyncError::Storage {
                reason: "retry deferred changes: a storage step failed",
            }
        })?;
        Ok(settled)
    }
}

pub use job_adapter::LorebookJobInput;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use lettuce_media::{
        AssetKind, AssetOrigin, AssetProvenanceV1, BlobState, MediaAsset, MediaAssetRepository,
        MediaAssetRepositoryError, MediaBlob, MediaBlobRepository, MediaKind, RetentionClass,
    };
    use lettuce_models::{
        CapabilityEvidence, CapabilityEvidenceSource, CustomAuth, CustomProviderConfig,
        ModelCapabilities, ModelKind, ModelProfile, ModelProfileConfig, ModelProfileRepository,
        ModelRepositoryError, ProviderAccount, ProviderAccountRepository, ProviderConfig,
        ProviderProtocol, QueryParameterName, SecretHeader,
    };
    use lettuce_settings::{
        GlobalSettingsStore, GlobalSettingsStoreError, HeaderName, SecretOwnerId, SecretPurpose,
        SecretRef,
    };
    use lettuce_types::{
        AssetId, CharacterId, ContentHash, GroupId, MediaBlobId, ModelProfileId, PageLimit,
        PageRequest, ProviderAccountId, Revision, TimestampMillis,
    };
    use rusqlite::{TransactionBehavior, params};

    use super::{
        Database, DatabaseError, DeleteFailurePoint, Migration, MigrationStep, apply_migrations,
        hex_encode,
    };

    #[test]
    fn history_tables_keep_lorebook_and_prompt_snapshots_without_foreign_keys() {
        let database = Database::open_in_memory().expect("database");
        let connection = database.connection().expect("connection");
        for (table, column, name) in [
            ("turn_lorebooks", "lorebook_id", "lorebook_name"),
            ("conversation_turns", "prompt_document_id", "prompt_name"),
            (
                "creation_lorebook_entry_runs",
                "lorebook_id",
                "lorebook_name",
            ),
            ("creation_lorebook_entry_runs", "prompt_id", "prompt_name"),
            ("creation_lorebook_keyword_runs", "prompt_id", "prompt_name"),
            ("creation_staged_lorebook_runs", "prompt_id", "prompt_name"),
            (
                "creation_staged_lorebook_writer_runs",
                "prompt_id",
                "prompt_name",
            ),
            (
                "creation_lorebook_apply_receipts",
                "lorebook_id",
                "lorebook_name",
            ),
            ("companion_soul_writer_runs", "prompt_id", "prompt_name"),
            (
                "prompt_documents",
                "derived_source_id",
                "derived_source_name",
            ),
        ] {
            let foreign: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_foreign_key_list(?1) WHERE \"from\" = ?2",
                    params![table, column],
                    |row| row.get(0),
                )
                .expect("foreign key lookup");
            assert_eq!(foreign, 0, "{table}.{column} still restricts deletion");
            let snapshot: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2",
                    params![table, name],
                    |row| row.get(0),
                )
                .expect("name column lookup");
            assert_eq!(snapshot, 1, "{table} has no {name} snapshot");
        }
    }

    fn sync_to(from: &Database, to: &Database, at: i64) -> usize {
        use lettuce_sync::{IncomingChangeRepository, LocalChangeJournal};
        from.journal_current_state(TimestampMillis::new(at))
            .expect("journal source state");
        to.journal_current_state(TimestampMillis::new(at))
            .expect("journal target state");
        let batch = from
            .outbound_changes(
                &to.local_frontier().expect("target frontier"),
                lettuce_sync::MAX_OUTBOUND_CHANGES,
                lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES,
            )
            .expect("outbound");
        if batch.changes.is_empty() {
            return 0;
        }
        let complete = crate::backup::restore_writer::tests::can_be_backed_up(&[from, to]);
        let id = lettuce_types::OperationId::new();
        to.stage_incoming_batch(
            lettuce_sync::SyncDeviceId::new(),
            id,
            &lettuce_sync::canonical_batch_hash(&batch.changes),
            &batch.changes,
            TimestampMillis::new(at),
        )
        .expect("stage");
        let result = to
            .apply_incoming_batch(id, TimestampMillis::new(at + 1))
            .expect("apply");
        assert_eq!(result.state, lettuce_sync::IncomingBatchState::Committed);
        if complete {
            crate::backup::restore_writer::tests::assert_backup_valid(to);
        }
        batch
            .changes
            .iter()
            .filter(|change| !matches!(change.entity().kind(), "persona_default" | "app_settings"))
            .count()
    }

    #[test]
    fn provider_accounts_and_model_profiles_converge_through_state_sync() {
        use lettuce_sync::LocalChangeJournal;
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        let model = ModelProfileRepository::upsert(&a, profile(account.id), None).expect("model");

        assert_eq!(sync_to(&a, &b, 100), 2);
        assert_eq!(
            ProviderAccountRepository::get(&b, account.id).expect("b account"),
            Some(account.clone())
        );
        assert_eq!(
            ModelProfileRepository::get(&b, model.id).expect("b model"),
            Some(model.clone())
        );
        assert_eq!(
            b.journal_current_state(TimestampMillis::new(110))
                .expect("rescan"),
            0
        );

        let renamed = ModelProfileRepository::upsert(
            &b,
            ModelProfile {
                display_name: "Renamed".into(),
                updated_at: TimestampMillis::new(120),
                ..model.clone()
            },
            Some(model.revision),
        )
        .expect("rename on b");
        assert_eq!(sync_to(&b, &a, 130), 1);
        assert_eq!(
            ModelProfileRepository::get(&a, model.id).expect("a model"),
            Some(renamed)
        );

        ModelProfileRepository::delete_and_clear_default(&a, model.id).expect("delete on a");
        assert_eq!(sync_to(&a, &b, 140), 1);
        assert_eq!(
            ModelProfileRepository::get(&b, model.id).expect("b model"),
            None
        );
        assert_eq!(sync_to(&a, &b, 150), 0);
        assert_eq!(sync_to(&b, &a, 160), 0);

        let second = ModelProfileRepository::upsert(&a, profile(account.id), None).expect("second");
        assert_eq!(sync_to(&a, &b, 200), 1);
        ModelProfileRepository::upsert(
            &a,
            ModelProfile {
                display_name: "Edited on a".into(),
                updated_at: TimestampMillis::new(210),
                ..second.clone()
            },
            Some(second.revision),
        )
        .expect("edit on a");
        ModelProfileRepository::delete_and_clear_default(&b, second.id).expect("delete on b");
        sync_to(&a, &b, 220);
        sync_to(&b, &a, 230);
        assert_eq!(ModelProfileRepository::get(&a, second.id).expect("a"), None);
        assert_eq!(ModelProfileRepository::get(&b, second.id).expect("b"), None);
        assert_eq!(sync_to(&a, &b, 240), 0);
        assert_eq!(sync_to(&b, &a, 250), 0);
    }

    #[test]
    fn a_changed_payload_schema_starts_the_journal_over_instead_of_blocking_sync() {
        use lettuce_sync::{
            CanonicalPayload, ChangeOperation, LocalChangeJournal, NewCanonicalChange, SyncEntity,
        };
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        assert_eq!(sync_to(&a, &b, 100), 1);
        let stale = NewCanonicalChange::new(
            SyncEntity::new("provider_account", account.id.to_string()).expect("entity"),
            ChangeOperation::Insert,
            None,
            Some(
                CanonicalPayload::new("provider_account.snapshot", 99, b"{}".to_vec())
                    .expect("payload"),
            ),
        )
        .expect("stale change");
        a.record_local_change(
            lettuce_types::OperationId::new(),
            stale,
            TimestampMillis::new(105),
        )
        .expect("journal a change in a retired payload version");
        let old_device = a
            .local_device_id(TimestampMillis::new(106))
            .expect("device");
        let model = ModelProfileRepository::upsert(&a, profile(account.id), None).expect("model");
        for database in [&a, &b] {
            database
                .connection()
                .expect("connection")
                .execute(
                    "UPDATE sync_journal_format SET schema_fingerprint = ?1",
                    ["00".repeat(32)],
                )
                .expect("simulate an update that changed payload schemas");
        }

        sync_to(&a, &b, 200);
        sync_to(&b, &a, 210);

        assert_ne!(
            a.local_device_id(TimestampMillis::new(220))
                .expect("device"),
            old_device
        );
        let stale_left: i64 = a
            .connection()
            .expect("connection")
            .query_row(
                "SELECT COUNT(*) FROM sync_changes WHERE payload_version = 99",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(stale_left, 0);
        assert_eq!(
            ModelProfileRepository::get(&b, model.id).expect("b model"),
            Some(model)
        );
        assert_eq!(
            ProviderAccountRepository::get(&b, account.id).expect("b account"),
            Some(account)
        );
        assert_eq!(sync_to(&a, &b, 230), 0);
        assert_eq!(sync_to(&b, &a, 240), 0);
    }

    /// An install that exchanged the shared companion relationship opens after migration 0072: its journal rows, conflicts and notices of that kind are gone and sync runs without the entity.
    #[test]
    fn a_journal_of_the_retired_shared_relationship_opens_and_sync_converges_without_it() {
        use lettuce_sync::LocalChangeJournal;
        let path = std::env::temp_dir().join(format!(
            "lettuce-retired-relationship-{}.db",
            AssetId::new()
        ));
        let entity = format!("{}:__default__", CharacterId::new());
        let kept = CharacterId::new().to_string();
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open file");
            super::configure(&connection, true).expect("configure");
            let before: Vec<_> = super::MIGRATIONS
                .iter()
                .copied()
                .filter(|migration| migration.id < 72)
                .collect();
            super::apply_migrations(&mut connection, &before).expect("schema before 0072");
            let device = lettuce_sync::SyncDeviceId::new().as_uuid().to_string();
            connection
                .execute(
                    "INSERT INTO sync_journal_format (id, schema_fingerprint) VALUES (1, ?1)",
                    ["bef15595905aeb1a5f89d2e0d2a1aa935346ffa437eb4fcc95dece8551b7211f"],
                )
                .expect("the fingerprint of the build that still exchanged the relationship");
            connection
                .execute(
                    "INSERT INTO sync_local_state (id, device_id, origin_sequence, hlc_wall_time, hlc_counter)
                     VALUES (1, ?1, 2, 100, 0)",
                    [&device],
                )
                .expect("device");
            let changes = [
                uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4().to_string(),
            ];
            for (sequence, (change, (operation, base))) in changes
                .iter()
                .zip([("insert", None), ("update", Some("c".repeat(64)))])
                .enumerate()
            {
                connection
                    .execute(
                        "INSERT INTO sync_changes (
                           change_id, operation_id, format_version, fingerprint, origin_device_id,
                           origin_sequence, hlc_wall_time, hlc_counter, entity_kind, entity_id,
                           operation, base_revision, payload_schema, payload_version, payload_bytes,
                           payload_hash, created_at
                         ) VALUES (?1, NULL, 1, ?2, ?3, ?4, 100, ?4, 'companion_relationship', ?5,
                                   ?6, ?7, 'companion.relationship', 1, X'7B7D', ?8, 100)",
                        params![
                            change,
                            ["a", "b"][sequence].repeat(64),
                            device,
                            i64::try_from(sequence).expect("sequence") + 1,
                            entity,
                            operation,
                            base,
                            ["c", "d"][sequence].repeat(64),
                        ],
                    )
                    .expect("journaled relationship change");
            }
            connection
                .execute(
                    "INSERT INTO sync_conflicts (
                       conflict_id, entity_kind, entity_id, current_change_id, incoming_change_id,
                       winning_side, current_payload, incoming_payload, detected_at
                     ) VALUES (?1, 'companion_relationship', ?2, ?3, ?4, 'current', X'7B7D', X'5B5D', 100)",
                    params![uuid::Uuid::new_v4().to_string(), entity, changes[0], changes[1]],
                )
                .expect("unresolved relationship conflict");
            for (kind, id) in [("companion_relationship", &entity), ("character", &kept)] {
                connection
                    .execute(
                        "INSERT INTO sync_carried_conflicts (
                           conflict_id, entity_kind, entity_id, winning_side, current_payload,
                           incoming_payload, detected_at, carried_at
                         ) VALUES (?1, ?2, ?3, 'current', X'7B7D', X'5B5D', 90, 95)",
                        params![uuid::Uuid::new_v4().to_string(), kind, id],
                    )
                    .expect("carried conflict");
                connection
                    .execute(
                        "INSERT INTO purge_notices (entity_kind, entity_id, reason, recorded_at)
                         VALUES ('sync_entity', ?1, 'conflict_carried', 95)",
                        [format!("{kind}/{id}")],
                    )
                    .expect("carried notice");
            }
            connection
                .execute(
                    "INSERT INTO sync_deleted_entities (entity_kind, entity_id, deleted_at)
                     VALUES ('companion_relationship', ?1, 99)",
                    [&entity],
                )
                .expect("recorded delete");
        }

        let a = Database::open(&path).expect("the upgraded file opens");
        {
            let connection = a.connection().expect("connection");
            let count = |sql: &str| -> i64 {
                connection
                    .query_row(sql, [], |row| row.get(0))
                    .expect("count")
            };
            assert_eq!(
                count(
                    "SELECT count(*) FROM sqlite_master WHERE tbl_name IN
                     ('companion_relationship_states', 'group_companion_persona_applications')"
                ),
                0
            );
            for table in ["sync_changes", "sync_conflicts", "sync_deleted_entities"] {
                assert_eq!(
                    count(&format!("SELECT count(*) FROM {table}")),
                    0,
                    "{table}"
                );
            }
            let left = |table: &str, column: &str| -> Vec<String> {
                connection
                    .prepare(&format!("SELECT {column} FROM {table} ORDER BY 1"))
                    .expect("statement")
                    .query_map([], |row| row.get(0))
                    .expect("rows")
                    .collect::<Result<_, _>>()
                    .expect("values")
            };
            assert_eq!(
                left("sync_carried_conflicts", "entity_id"),
                vec![kept.clone()]
            );
            assert_eq!(
                left("purge_notices", "entity_id"),
                vec![format!("character/{kept}")]
            );
            assert_eq!(
                count(
                    "SELECT count(*) FROM sqlite_master
                     WHERE type = 'trigger' AND name = 'sync_conflicts_no_delete'"
                ),
                1
            );
        }
        assert!(
            lettuce_sync::SyncConflictRepository::unresolved_sync_conflicts(&a)
                .expect("conflicts")
                .is_empty()
        );

        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        assert_eq!(sync_to(&a, &b, 200), 1);
        sync_to(&b, &a, 210);
        assert_eq!(
            ProviderAccountRepository::get(&b, account.id).expect("b account"),
            Some(account)
        );
        assert_eq!(sync_to(&a, &b, 220), 0);
        assert_eq!(sync_to(&b, &a, 230), 0);
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(240))
                    .expect("rescan"),
                0
            );
            let retired: i64 = database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT count(*) FROM sync_changes WHERE entity_kind = 'companion_relationship'",
                    [],
                    |row| row.get(0),
                )
                .expect("count");
            assert_eq!(retired, 0);
        }
        drop(a);
        drop(Database::open(&path).expect("the file opens again"));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn a_journal_restart_carries_a_delete_no_scan_journaled_yet() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        let model = ModelProfileRepository::upsert(&a, profile(account.id), None).expect("model");
        assert_eq!(sync_to(&a, &b, 100), 2);
        ModelProfileRepository::delete_and_clear_default(&a, model.id).expect("delete on a");
        for database in [&a, &b] {
            database
                .connection()
                .expect("connection")
                .execute(
                    "UPDATE sync_journal_format SET schema_fingerprint = ?1",
                    ["00".repeat(32)],
                )
                .expect("simulate an update that changed payload schemas");
        }

        sync_to(&a, &b, 200);
        sync_to(&b, &a, 210);

        assert_eq!(
            ModelProfileRepository::get(&b, model.id).expect("b model"),
            None
        );
        assert_eq!(
            ModelProfileRepository::get(&a, model.id).expect("a model"),
            None
        );
        assert_eq!(sync_to(&a, &b, 230), 0);
        assert_eq!(sync_to(&b, &a, 240), 0);
    }

    #[test]
    fn a_committed_batch_keeps_no_second_copy_of_its_changes() {
        use lettuce_sync::IncomingChangeRepository;
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        ModelProfileRepository::upsert(&a, profile(account.id), None).expect("model");
        assert_eq!(sync_to(&a, &b, 100), 2);
        let (batches, staged): (i64, i64) = b
            .connection()
            .expect("connection")
            .query_row(
                "SELECT (SELECT COUNT(*) FROM sync_incoming_batches WHERE state = 'committed'),
                        (SELECT COUNT(*) FROM sync_incoming_changes)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("counts");
        assert_eq!((batches, staged), (1, 0));
        let batch: String = b
            .connection()
            .expect("connection")
            .query_row("SELECT batch_id FROM sync_incoming_batches", [], |row| {
                row.get(0)
            })
            .expect("batch");
        let replay = b
            .apply_incoming_batch(batch.parse().expect("id"), TimestampMillis::new(200))
            .expect("replay");
        assert_eq!(replay.state, lettuce_sync::IncomingBatchState::Committed);
    }

    #[test]
    fn an_older_edit_synced_later_loses_to_a_newer_one() {
        use lettuce_sync::LocalChangeJournal;
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        let model = ModelProfileRepository::upsert(&a, profile(account.id), None).expect("model");
        sync_to(&a, &b, 100);
        let on_b = ModelProfileRepository::get(&b, model.id)
            .expect("b model")
            .expect("present");
        ModelProfileRepository::upsert(
            &a,
            ModelProfile {
                display_name: "Monday on a".into(),
                updated_at: TimestampMillis::new(300),
                ..model.clone()
            },
            Some(model.revision),
        )
        .expect("older edit on a");
        let newer = ModelProfileRepository::upsert(
            &b,
            ModelProfile {
                display_name: "Wednesday on b".into(),
                updated_at: TimestampMillis::new(500),
                ..on_b.clone()
            },
            Some(on_b.revision),
        )
        .expect("newer edit on b");
        b.journal_current_state(TimestampMillis::new(1_000))
            .expect("b scans first");
        a.journal_current_state(TimestampMillis::new(1_100))
            .expect("a scans later");

        sync_to(&a, &b, 1_200);
        sync_to(&b, &a, 1_300);

        for database in [&a, &b] {
            assert_eq!(
                ModelProfileRepository::get(database, model.id)
                    .expect("model")
                    .expect("present")
                    .display_name,
                newer.display_name
            );
        }
    }

    #[test]
    fn draft_model_paths_stay_on_their_device_while_the_profile_syncs() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(
            &a,
            ProviderAccount {
                provider_kind: "llamacpp".into(),
                protocol: ProviderProtocol::LlamaCpp,
                label: "Local".into(),
                endpoint: None,
                allow_invalid_tls: false,
                api_key_ref: None,
                secret_headers: Vec::new(),
                config: ProviderConfig::Standard,
                ..provider()
            },
            None,
        )
        .expect("account");
        let mut local = profile(account.id);
        local.external_model_id = "/home/a/models/mira-8b.gguf".into();
        let llama = &mut local.config.llama_cpp;
        llama.mtp_model_path = Some("/home/a/models/mtp-mira-8b.gguf".into());
        llama.dflash_enabled = Some(true);
        llama.dflash_model_path = Some("/home/a/models/mira-8b-dflash.gguf".into());
        let on_a = ModelProfileRepository::upsert(&a, local, None).expect("model on a");

        sync_to(&a, &b, 100);
        let on_b = ModelProfileRepository::get(&b, on_a.id)
            .expect("b model")
            .expect("present");
        assert_eq!(on_b.config.llama_cpp.dflash_model_path, None);
        assert_eq!(on_b.config.llama_cpp.mtp_model_path, None);
        assert_eq!(on_b.config.llama_cpp.dflash_enabled, Some(true));

        let edited = ModelProfileRepository::upsert(
            &b,
            ModelProfile {
                display_name: "Edited on b".into(),
                updated_at: TimestampMillis::new(120),
                ..on_b.clone()
            },
            Some(on_b.revision),
        )
        .expect("edit on b");
        sync_to(&b, &a, 130);
        let after = ModelProfileRepository::get(&a, on_a.id)
            .expect("a model")
            .expect("present");
        assert_eq!(after.display_name, edited.display_name);
        assert_eq!(
            after.config.llama_cpp.dflash_model_path,
            on_a.config.llama_cpp.dflash_model_path
        );
        assert_eq!(
            after.config.llama_cpp.mtp_model_path,
            on_a.config.llama_cpp.mtp_model_path
        );
    }

    #[test]
    fn a_lorebook_larger_than_a_batch_travels_in_a_batch_of_its_own() {
        use lettuce_context::{LorebookEntryDraft, LorebookMetadataDraft, LorebookRepository};
        use lettuce_sync::{IncomingChangeRepository, LocalChangeJournal};
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let entries = (0..5)
            .map(|index| LorebookEntryDraft {
                title: format!("Chapter {index}"),
                enabled: true,
                always_active: false,
                keywords: vec![format!("chapter{index}")],
                secondary_keywords: Vec::new(),
                secondary_logic: Default::default(),
                case_sensitive: false,
                match_mode: Default::default(),
                content: "w".repeat(3_500_000),
                priority: 1,
            })
            .collect();
        let book = LorebookRepository::create(
            &a,
            LorebookMetadataDraft {
                name: "Imported world".into(),
                detection_policy: Default::default(),
                icon_asset_id: None,
                behavior_version: Default::default(),
            },
            entries,
            TimestampMillis::new(10),
        )
        .expect("lorebook");
        a.journal_current_state(TimestampMillis::new(100))
            .expect("journal a");
        b.journal_current_state(TimestampMillis::new(100))
            .expect("journal b");
        let mut largest = 0;
        loop {
            let batch = a
                .outbound_changes(
                    &b.local_frontier().expect("frontier"),
                    lettuce_sync::MAX_OUTBOUND_CHANGES,
                    lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES,
                )
                .expect("outbound");
            if batch.changes.is_empty() {
                break;
            }
            if batch.payload_bytes > lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES {
                assert_eq!(batch.changes.len(), 1);
            }
            largest = largest.max(batch.payload_bytes);
            let id = lettuce_types::OperationId::new();
            b.stage_incoming_batch(
                lettuce_sync::SyncDeviceId::new(),
                id,
                &lettuce_sync::canonical_batch_hash(&batch.changes),
                &batch.changes,
                TimestampMillis::new(110),
            )
            .expect("stage");
            assert_eq!(
                b.apply_incoming_batch(id, TimestampMillis::new(111))
                    .expect("apply")
                    .state,
                lettuce_sync::IncomingBatchState::Committed
            );
        }
        assert!(largest > lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES);
        assert_eq!(
            LorebookRepository::get(&b, book.book.id).expect("book"),
            Some(book)
        );
    }

    #[test]
    fn settled_playground_history_syncs_with_its_images_and_deletes() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        a.connection()
            .expect("connection")
            .execute_batch(
                "INSERT INTO playground_history (id, origin, job_id, created_at, provider_kind,
                   model_name, prompt, params_json, status)
                 VALUES ('entry-done', 'generated', 'job-done', 10, 'openai', 'Model',
                   'A lighthouse', '{}', 'succeeded'),
                        ('entry-running', 'generated', 'job-running', 20, 'openai', 'Model',
                   'A harbor', '{}', 'pending');
                 INSERT INTO playground_history_images (history_id, ordinal, url, width, height)
                 VALUES ('entry-done', 0, 'https://example.invalid/a.png', 512, 512);",
            )
            .expect("history");
        sync_to(&a, &b, 100);
        let rows = |database: &Database| -> Vec<(String, String, i64)> {
            database
                .connection()
                .expect("connection")
                .prepare(
                    "SELECT history.id, history.status, count(image.ordinal)
                     FROM playground_history history
                     LEFT JOIN playground_history_images image ON image.history_id = history.id
                     GROUP BY history.id ORDER BY history.id",
                )
                .expect("statement")
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .expect("rows")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("collect")
        };
        assert_eq!(
            rows(&b),
            vec![("entry-done".to_owned(), "succeeded".to_owned(), 1)]
        );
        a.connection()
            .expect("connection")
            .execute("DELETE FROM playground_history WHERE id = 'entry-done'", [])
            .expect("delete");
        sync_to(&a, &b, 200);
        assert!(rows(&b).is_empty());
    }

    #[test]
    fn lorebooks_personas_and_their_bindings_converge_through_state_sync() {
        use lettuce_characters::{Persona, PersonaRepository};
        use lettuce_context::{
            BindingInsertionTarget, LorebookBindingCreate, LorebookEntryDraft,
            LorebookMetadataDraft, LorebookRepository, PersonaLorebookBindingRepository,
        };
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let book = LorebookRepository::create(
            &a,
            LorebookMetadataDraft {
                name: "World".into(),
                detection_policy: Default::default(),
                icon_asset_id: None,
                behavior_version: Default::default(),
            },
            vec![LorebookEntryDraft {
                title: "Harbor".into(),
                enabled: true,
                always_active: false,
                keywords: vec!["harbor".into(), "docks".into()],
                secondary_keywords: Vec::new(),
                secondary_logic: Default::default(),
                case_sensitive: false,
                match_mode: Default::default(),
                content: "The harbor never sleeps.".into(),
                priority: 3,
            }],
            TimestampMillis::new(10),
        )
        .expect("lorebook");
        let persona = PersonaRepository::create(
            &a,
            Persona::new(
                lettuce_types::PersonaId::new(),
                "Traveler".into(),
                "Visits the harbor".into(),
                TimestampMillis::new(10),
            )
            .expect("persona"),
        )
        .expect("create persona");
        a.bind_persona_lorebook(
            persona.id,
            persona.revision,
            LorebookBindingCreate {
                lorebook_id: book.book.id,
                target: BindingInsertionTarget::Append,
            },
            TimestampMillis::new(20),
        )
        .expect("bind");

        sync_to(&a, &b, 100);
        assert_eq!(
            LorebookRepository::get(&b, book.book.id).expect("book"),
            Some(book)
        );
        assert_eq!(
            PersonaRepository::get(&b, persona.id).expect("persona"),
            PersonaRepository::get(&a, persona.id).expect("persona")
        );
        assert_eq!(
            b.list_persona_bindings(persona.id).expect("b bindings"),
            a.list_persona_bindings(persona.id).expect("a bindings")
        );

        let bound = PersonaRepository::get(&b, persona.id)
            .expect("persona")
            .expect("present");
        b.unbind_persona_lorebook(
            persona.id,
            bound.revision,
            a.list_persona_bindings(persona.id).expect("bindings")[0].lorebook_id,
            TimestampMillis::new(200),
        )
        .expect("unbind on b");
        sync_to(&b, &a, 300);
        assert!(
            a.list_persona_bindings(persona.id)
                .expect("a bindings")
                .is_empty()
        );
        assert_eq!(
            PersonaRepository::get(&a, persona.id).expect("persona"),
            PersonaRepository::get(&b, persona.id).expect("persona")
        );
        assert_eq!(sync_to(&a, &b, 400) + sync_to(&b, &a, 500), 0);
    }

    #[test]
    fn a_fresh_device_does_not_overwrite_edited_settings() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let stored = GlobalSettingsStore::load(&a).expect("settings");
        let saved = GlobalSettingsStore::save(
            &a,
            lettuce_settings::GlobalSettings {
                analytics_enabled: false,
                ..stored.settings.clone()
            },
            None,
            stored.revision,
        )
        .expect("save on a");
        sync_to(&b, &a, 100);
        sync_to(&a, &b, 110);
        assert_eq!(GlobalSettingsStore::load(&a).expect("a"), saved);
        assert_eq!(GlobalSettingsStore::load(&b).expect("b"), saved);
    }

    #[test]
    fn device_embedding_keeps_sync_hash_and_seed_identity() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let before =
            crate::sync_load_app_settings(&b.connection().expect("connection")).expect("snapshot");
        let before_bytes = serde_json::to_vec(&before).expect("bytes");
        let (_, _, _, revision) = b.settings_snapshot().expect("settings");
        b.save_device_embedding(
            lettuce_settings::DeviceEmbeddingSettings {
                max_tokens: Some(1024),
                ..Default::default()
            },
            revision,
        )
        .expect("device edit");
        let after =
            crate::sync_load_app_settings(&b.connection().expect("connection")).expect("snapshot");
        assert_eq!(
            blake3::hash(&before_bytes),
            blake3::hash(&serde_json::to_vec(&after).expect("bytes"))
        );
        let stored = GlobalSettingsStore::load(&a).expect("settings");
        let mut changed = stored.settings;
        changed.message_context_window = 77;
        let saved =
            GlobalSettingsStore::save(&a, changed, None, stored.revision).expect("peer edit");
        sync_to(&a, &b, 100);
        assert_eq!(GlobalSettingsStore::load(&b).expect("b"), saved);
    }

    #[test]
    fn app_settings_converge_through_state_sync() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        let model = ModelProfileRepository::upsert(&a, profile(account.id), None).expect("model");
        let stored = GlobalSettingsStore::load(&a).expect("settings");
        let saved = GlobalSettingsStore::save(
            &a,
            lettuce_settings::GlobalSettings {
                analytics_enabled: false,
                message_context_window: 77,
                ..stored.settings.clone()
            },
            Some(model.id),
            stored.revision,
        )
        .expect("save on a");
        sync_to(&a, &b, 100);
        sync_to(&b, &a, 110);
        assert_eq!(GlobalSettingsStore::load(&b).expect("b"), saved);
        assert_eq!(GlobalSettingsStore::load(&a).expect("a"), saved);

        ModelProfileRepository::delete_and_clear_default(&a, model.id).expect("delete model");
        sync_to(&a, &b, 200);
        assert_eq!(ModelProfileRepository::get(&b, model.id).expect("b"), None);
        assert_eq!(
            GlobalSettingsStore::load(&b).expect("b"),
            GlobalSettingsStore::load(&a).expect("a")
        );
        assert_eq!(sync_to(&a, &b, 300) + sync_to(&b, &a, 400), 0);
    }

    #[test]
    fn a_delete_beats_every_concurrent_update_relayed_through_a_third_device() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let c = Database::open_in_memory().expect("c");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        let model = ModelProfileRepository::upsert(&a, profile(account.id), None).expect("model");
        sync_to(&a, &b, 10);
        sync_to(&a, &c, 11);
        ModelProfileRepository::delete_and_clear_default(&a, model.id).expect("delete on a");
        let first = ModelProfileRepository::upsert(
            &b,
            ModelProfile {
                display_name: "First edit".into(),
                ..model.clone()
            },
            Some(model.revision),
        )
        .expect("first edit");
        sync_to(&b, &c, 20);
        ModelProfileRepository::upsert(
            &b,
            ModelProfile {
                display_name: "Second edit".into(),
                ..first.clone()
            },
            Some(first.revision),
        )
        .expect("second edit");
        sync_to(&b, &c, 30);

        sync_to(&c, &a, 40);
        assert_eq!(ModelProfileRepository::get(&a, model.id).expect("a"), None);
        sync_to(&a, &b, 50);
        sync_to(&a, &c, 60);
        for device in [&a, &b, &c] {
            assert_eq!(
                ModelProfileRepository::get(device, model.id).expect("model"),
                None
            );
        }
        assert_eq!(
            sync_to(&a, &b, 70) + sync_to(&b, &c, 80) + sync_to(&c, &a, 90),
            0
        );
    }

    #[test]
    fn a_refused_account_delete_and_its_orphaned_model_converge() {
        let a = Database::open_in_memory().expect("a");
        let b = Database::open_in_memory().expect("b");
        let account = ProviderAccountRepository::upsert(&a, provider(), None).expect("account");
        sync_to(&a, &b, 10);
        ProviderAccountRepository::delete(&a, account.id).expect("delete on a");
        let model = ModelProfileRepository::upsert(&b, profile(account.id), None).expect("model");

        sync_to(&a, &b, 20);
        assert!(
            ProviderAccountRepository::get(&b, account.id)
                .expect("b")
                .is_some()
        );
        sync_to(&b, &a, 30);
        sync_to(&a, &b, 40);
        sync_to(&b, &a, 50);

        for device in [&a, &b] {
            assert!(
                ProviderAccountRepository::get(device, account.id)
                    .expect("account")
                    .is_some()
            );
            assert_eq!(
                ModelProfileRepository::get(device, model.id).expect("model"),
                None
            );
        }
        assert_eq!(sync_to(&a, &b, 60) + sync_to(&b, &a, 70), 0);
    }

    fn provider() -> ProviderAccount {
        let id = ProviderAccountId::new();
        ProviderAccount {
            id,
            secret_owner_id: SecretOwnerId::new(),
            provider_kind: "openrouter".into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            label: "OpenRouter".into(),
            endpoint: Some("https://openrouter.ai/api/v1".into()),
            enabled: true,
            streaming_enabled: false,
            allow_invalid_tls: true,
            api_key_ref: Some(SecretRef::new()),
            secret_headers: vec![SecretHeader {
                name: HeaderName::new("X-Private").expect("valid header"),
                secret_ref: SecretRef::new(),
            }],
            config: ProviderConfig::Custom(CustomProviderConfig {
                chat_path: "/chat/completions".into(),
                models_path: Some("/models".into()),
                streaming: true,
                auth: CustomAuth::Bearer,
                ..Default::default()
            }),
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(10),
            updated_at: TimestampMillis::new(10),
        }
    }

    fn profile(account: ProviderAccountId) -> ModelProfile {
        ModelProfile {
            id: ModelProfileId::new(),
            provider_account_id: account,
            external_model_id: "example/model".into(),
            display_name: "Example".into(),
            kind: ModelKind::Chat,
            config: ModelProfileConfig {
                llama_cpp: Default::default(),
                stable_diffusion: Default::default(),
                feature_parameters: Default::default(),
                chat_parameters: lettuce_models::ChatParameterProfile {
                    temperature: Some(0.8),
                    context_length: Some(32_768),
                    max_output_tokens: Some(2_048),
                    ..Default::default()
                },
                capabilities: lettuce_models::ModelCapabilities::default(),
            },
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(20),
            updated_at: TimestampMillis::new(20),
        }
    }

    fn media_blob(hash_byte: char, kind: MediaKind) -> MediaBlob {
        MediaBlob {
            id: MediaBlobId::new(),
            content_hash: ContentHash::parse(hash_byte.to_string().repeat(64)).expect("hash"),
            kind,
            mime_type: match kind {
                MediaKind::Image => "image/webp",
                MediaKind::Audio => "audio/mpeg",
                MediaKind::Video => "video/mp4",
                MediaKind::Document => "application/pdf",
            }
            .into(),
            byte_size: 42,
            width: None,
            height: None,
            duration_ms: None,
            validation_version: 1,
            state: BlobState::Staged,
            created_at: TimestampMillis::new(10),
            updated_at: TimestampMillis::new(10),
        }
    }

    fn ready_blob(database: &Database, hash_byte: char, kind: MediaKind) -> MediaBlob {
        let blob = MediaBlobRepository::register(database, media_blob(hash_byte, kind))
            .expect("register blob");
        MediaBlobRepository::finalize_staged_to_ready(database, blob.id, blob.updated_at)
            .expect("ready blob")
    }

    fn media_asset(id: AssetId, blob_id: MediaBlobId, kind: AssetKind) -> MediaAsset {
        MediaAsset::new(
            id,
            blob_id,
            kind,
            AssetOrigin::Upload,
            RetentionClass::Library,
            AssetProvenanceV1::default(),
            Revision::INITIAL,
            TimestampMillis::new(20),
            TimestampMillis::new(20),
        )
        .expect("valid media asset")
    }

    fn insert_group_model_reference(
        database: &Database,
        model_profile_id: ModelProfileId,
    ) -> (GroupId, CharacterId) {
        let group_id = GroupId::new();
        let character_id = CharacterId::new();
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "INSERT INTO characters (id,status,name,normalized_name,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,voice_autoplay,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Member','member','{}','{}','{}','roleplay','manual',0,'{}',1,1,1)",
                [character_id.to_string()],
            )
            .expect("group character fixture");
        connection
            .execute(
                "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,background_blob_kind,revision,created_at,updated_at) VALUES (?1,'active','Cast','cast','conversation','inherit','llm','manual',0,'{}','image',1,1,1)",
                [group_id.to_string()],
            )
            .expect("group fixture");
        connection
            .execute(
                "INSERT INTO group_members (group_id,character_id,ordinal,muted,model_profile_override_id) VALUES (?1,?2,0,0,?3)",
                rusqlite::params![group_id.to_string(), character_id.to_string(), model_profile_id.to_string()],
            )
            .expect("group model reference");
        (group_id, character_id)
    }

    #[test]
    fn a_database_from_a_newer_build_refuses_to_open() {
        let path = std::env::temp_dir().join(format!("lettuce-newer-schema-{}.db", AssetId::new()));
        drop(Database::open(&path).expect("create database"));
        rusqlite::Connection::open(&path)
            .expect("raw connection")
            .execute(
                "INSERT INTO schema_migrations (id, checksum, applied_at) VALUES (999, 'future', 1)",
                [],
            )
            .expect("future migration");
        rusqlite::Connection::open(&path)
            .expect("raw connection")
            .pragma_update(None, "journal_mode", "DELETE")
            .expect("leave WAL mode");
        assert!(matches!(
            Database::open(&path),
            Err(DatabaseError::NewerSchema { id: 999 })
        ));
        let mode: String = rusqlite::Connection::open(&path)
            .expect("raw connection")
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("journal mode");
        assert_eq!(mode, "delete", "a refused open must not write to the file");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn migration_is_idempotent_and_checksum_protected() {
        let database = Database::open_in_memory().expect("open database");
        let mut connection = database.connection().expect("database lock");
        apply_migrations(
            &mut connection,
            &[
                super::MIGRATION_1,
                super::MIGRATION_2,
                super::MIGRATION_3,
                super::MIGRATION_4,
                super::MIGRATION_5,
            ],
        )
        .expect("repeat migration");
        let count: u32 = connection
            .query_row("SELECT count(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("migration count");
        assert_eq!(
            count,
            u32::try_from(super::MIGRATIONS.len()).expect("migration count")
        );

        let changed = Migration {
            id: 1,
            step: MigrationStep::Sql("SELECT 1;"),
        };
        assert!(matches!(
            apply_migrations(&mut connection, &[changed]),
            Err(DatabaseError::MigrationChecksum { id: 1 })
        ));
        let changed = Migration {
            id: 2,
            step: MigrationStep::Sql("SELECT 2;"),
        };
        assert!(matches!(
            apply_migrations(&mut connection, &[changed]),
            Err(DatabaseError::MigrationChecksum { id: 2 })
        ));
        let changed = Migration {
            id: 3,
            step: MigrationStep::Sql("SELECT 3;"),
        };
        assert!(matches!(
            apply_migrations(&mut connection, &[changed]),
            Err(DatabaseError::MigrationChecksum { id: 3 })
        ));
        let changed = Migration {
            id: 4,
            step: MigrationStep::Sql("SELECT 4;"),
        };
        assert!(matches!(
            apply_migrations(&mut connection, &[changed]),
            Err(DatabaseError::MigrationChecksum { id: 4 })
        ));
        let changed = Migration {
            id: 5,
            step: MigrationStep::Sql("SELECT 5;"),
        };
        assert!(matches!(
            apply_migrations(&mut connection, &[changed]),
            Err(DatabaseError::MigrationChecksum { id: 5 })
        ));
    }

    #[test]
    fn m7_file_upgrades_to_m8_and_rejects_checksum_tampering() {
        let path = std::env::temp_dir().join(format!("lettuce-m7-m8-{}.db", MediaBlobId::new()));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open m7 file");
            super::configure(&connection, true).expect("configure m7 file");
            super::apply_migrations(
                &mut connection,
                &[
                    super::MIGRATION_1,
                    super::MIGRATION_2,
                    super::MIGRATION_3,
                    super::MIGRATION_4,
                    super::MIGRATION_5,
                    super::MIGRATION_6,
                    super::MIGRATION_7,
                ],
            )
            .expect("apply m1-m7");
        }
        let database = Database::open(&path).expect("upgrade m7 file");
        let mut connection = database.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        let conversation_tables: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name IN ('conversations', 'conversation_snapshot_artifacts', 'generation_attempts')",
                [],
                |row| row.get(0),
            )
            .expect("conversation tables");
        assert_eq!(conversation_tables, 3);
        for column in [
            "target_kind",
            "target_message_id",
            "target_parent_message_id",
            "target_prior_candidate_id",
            "retry_of_turn_id",
            "guidance",
            "requested_model_override_json",
            "forced_speaker_participant_id",
            "swap_roles",
            "prompt_entry_ids_json",
        ] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('conversation_turns') WHERE name = ?1",
                    [column],
                    |row| row.get(0),
                )
                .expect("final column lookup");
            assert_eq!(present, 1, "missing final column {column}");
        }
        for trigger in [
            "conversation_turn_final_insert_contract",
            "conversation_turn_final_update_contract",
            "conversation_turn_retry_source_delete",
            "conversation_turn_selected_speaker_character_final_insert",
            "conversation_turn_selected_speaker_character_final_update",
        ] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND name = ?1",
                    [trigger],
                    |row| row.get(0),
                )
                .expect("final trigger lookup");
            assert_eq!(present, 1, "missing final trigger {trigger}");
        }
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("final M8 transaction");
        transaction
            .execute(
                "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json, revision, created_at, updated_at) VALUES ('upgrade-conversation', 'direct', 'active', 'Upgrade', 'upgrade-branch', '{\"format_version\":1,\"value\":null}', 1, 0, 0)",
                [],
            )
            .expect("upgrade conversation");
        transaction
            .execute(
                "INSERT INTO conversation_branches (conversation_id, id, status, revision, created_at, updated_at) VALUES ('upgrade-conversation', 'upgrade-branch', 'active', 1, 0, 0)",
                [],
            )
            .expect("upgrade branch");
        transaction
            .execute(
                "INSERT INTO conversation_participants (conversation_id, id, role, ordinal, source_kind, enabled, muted, display_name, model_selection_json, revision, created_at, updated_at) VALUES ('upgrade-conversation', 'upgrade-user', 'user', 0, 'user', 1, 0, 'User', '{\"format_version\":1,\"value\":null}', 1, 0, 0)",
                [],
            )
            .expect("upgrade participant");
        transaction
            .execute(
                "INSERT INTO conversation_message_revisions (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at) VALUES ('upgrade-conversation', 'upgrade-revision', 'upgrade-message', 'upgrade-branch', 1, '{\"format_version\":1,\"value\":[]}', 0)",
                [],
            )
            .expect("upgrade revision");
        transaction
            .execute(
                "INSERT INTO conversation_messages (conversation_id, id, branch_id, author_participant_id, role, timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited, active_revision_id, revision, created_at, updated_at) VALUES ('upgrade-conversation', 'upgrade-message', 'upgrade-branch', 'upgrade-user', 'user', 1, 0, 0, 'visible', 0, 0, 'upgrade-revision', 1, 0, 0)",
                [],
            )
            .expect("upgrade message");
        transaction
            .execute(
                "INSERT INTO conversation_turns (conversation_id, id, branch_id, operation, input_kind, user_message_id, idempotency_key, status, target_kind, target_message_id, target_parent_message_id, revision, created_at, updated_at) VALUES ('upgrade-conversation', 'upgrade-turn', 'upgrade-branch', 'send', 'user_message', 'upgrade-message', 'upgrade-turn-key', 'created', 'new_assistant', 'upgrade-target', 'upgrade-message', 1, 0, 0)",
                [],
            )
            .expect("valid final turn");
        transaction
            .execute(
                "INSERT INTO conversation_settings (conversation_id, revision, author_note_provenance, memory_provenance, model_provenance, voice_provenance, prompt_provenance, lorebooks_provenance, persona_provenance, scene_provenance, created_at, updated_at) VALUES ('upgrade-conversation', 1, 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 0, 0)",
                [],
            )
            .expect("valid canonical settings");
        assert!(transaction
            .execute(
                "INSERT INTO conversation_turns (conversation_id, id, branch_id, operation, input_kind, user_message_id, idempotency_key, status, target_kind, target_message_id, target_parent_message_id, revision, created_at, updated_at) VALUES ('upgrade-conversation', 'missing-target', 'upgrade-branch', 'send', 'user_message', 'upgrade-message', 'missing-target-key', 'created', NULL, NULL, NULL, 1, 0, 0)",
                [],
            )
            .is_err());
        assert!(transaction
            .execute(
                "INSERT INTO conversation_settings (conversation_id, revision, author_note, author_note_provenance, memory_provenance, model_provenance, voice_provenance, prompt_provenance, lorebooks_provenance, persona_provenance, scene_provenance, created_at, updated_at) VALUES ('upgrade-conversation', 2, 'forged', 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 'disabled', 0, 0)",
                [],
            )
            .is_err());
        assert!(transaction
            .execute(
                "UPDATE conversation_settings SET author_note_provenance = 'current_override' WHERE conversation_id = 'upgrade-conversation'",
                [],
            )
            .is_err());
        transaction.commit().expect("final M8 commit");
        drop(connection);
        drop(database);
        let tampered = rusqlite::Connection::open(&path).expect("reopen database");
        tampered
            .execute(
                "UPDATE schema_migrations SET checksum = 'tampered' WHERE id = 8",
                [],
            )
            .expect("tamper checksum");
        drop(tampered);
        assert!(matches!(
            Database::open(&path),
            Err(DatabaseError::MigrationChecksum { id: 8 })
        ));
        let repaired = rusqlite::Connection::open(&path).expect("reopen tampered database");
        repaired
            .execute(
                "UPDATE schema_migrations SET checksum = ?1 WHERE id = 8",
                [super::migration_checksum(
                    super::MIGRATION_8.checksum_source(),
                )],
            )
            .expect("repair checksum");
        drop(repaired);
        Database::open(&path).expect("reopen repaired m8 file");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn m8_file_has_final_runtime_contract_and_checksums() {
        let path = std::env::temp_dir().join(format!("lettuce-m8-final-{}.db", MediaBlobId::new()));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open m8 file");
            super::configure(&connection, true).expect("configure m8 file");
            super::apply_migrations(
                &mut connection,
                &[
                    super::MIGRATION_1,
                    super::MIGRATION_2,
                    super::MIGRATION_3,
                    super::MIGRATION_4,
                    super::MIGRATION_5,
                    super::MIGRATION_6,
                    super::MIGRATION_7,
                    super::MIGRATION_8,
                ],
            )
            .expect("apply m1-m8");
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("M8 fixture transaction");
            for (conversation_id, branch_id, author_note, author_provenance) in [
                (
                    "m8-settings-launch",
                    "m8-branch-launch",
                    None::<&str>,
                    "launch_inherited",
                ),
                ("m8-settings-blank", "m8-branch-blank", None, "disabled"),
            ] {
                transaction
                    .execute(
                        "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json, revision, created_at, updated_at) VALUES (?1, 'direct', 'active', 'M8 settings', ?2, '{\"format_version\":1,\"value\":null}', 1, 0, 0)",
                        params![conversation_id, branch_id],
                    )
                    .expect("M8 settings conversation");
                transaction
                    .execute(
                        "INSERT INTO conversation_branches (conversation_id, id, status, revision, created_at, updated_at) VALUES (?1, ?2, 'active', 1, 0, 0)",
                        params![conversation_id, branch_id],
                    )
                    .expect("M8 settings branch");
                if conversation_id == "m8-settings-launch" {
                    transaction
                        .execute(
                            "INSERT INTO conversation_participants (conversation_id, id, role, ordinal, source_kind, enabled, muted, display_name, model_selection_json, revision, created_at, updated_at) VALUES (?1, 'm8-user-participant', 'user', 0, 'user', 1, 0, 'M8 User', '{\"format_version\":1,\"value\":null}', 1, 0, 0)",
                            params![conversation_id],
                        )
                        .expect("M8 user participant");
                    transaction
                        .execute(
                            "INSERT INTO conversation_message_revisions (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at) VALUES (?1, 'm8-user-revision', 'm8-user-message', ?2, 1, '{\"format_version\":1,\"value\":null}', 0)",
                            params![conversation_id, branch_id],
                        )
                        .expect("M8 user revision");
                    transaction
                        .execute(
                            "INSERT INTO conversation_messages (conversation_id, id, branch_id, author_participant_id, role, timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited, active_revision_id, revision, created_at, updated_at) VALUES (?1, 'm8-user-message', ?2, 'm8-user-participant', 'user', 1, 0, 0, 'visible', 0, 0, 'm8-user-revision', 1, 0, 0)",
                            params![conversation_id, branch_id],
                        )
                        .expect("M8 user message");
                    transaction
                        .execute(
                            "INSERT INTO conversation_turns (conversation_id, id, branch_id, operation, input_kind, user_message_id, idempotency_key, status, target_kind, target_message_id, target_parent_message_id, revision, created_at, updated_at) VALUES (?1, 'm8-turn', ?2, 'send', 'user_message', 'm8-user-message', 'm8-turn-key', 'created', 'new_assistant', 'm8-target-message', 'm8-user-message', 1, 0, 0)",
                            params![conversation_id, branch_id],
                        )
                        .expect("M8 generation turn");
                }
                transaction
                    .execute(
                        "INSERT INTO conversation_settings (conversation_id, revision, author_note, author_note_provenance, memory_provenance, model_provenance, voice_provenance, prompt_provenance, lorebooks_provenance, persona_provenance, scene_provenance, created_at, updated_at) VALUES (?1, 1, ?2, ?3, 'launch_inherited', 'disabled', 'disabled', 'launch_inherited', 'launch_inherited', 'launch_inherited', 'launch_inherited', 0, 0)",
                        params![conversation_id, author_note, author_provenance],
                    )
                    .expect("M8 settings row");
            }
            transaction.commit().expect("M8 settings fixture commit");
        }
        let database = Database::open(&path).expect("upgrade m8 file");
        let connection = database.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        for column in [
            "target_kind",
            "target_message_id",
            "target_parent_message_id",
            "target_prior_candidate_id",
            "retry_of_turn_id",
            "guidance",
            "requested_model_override_json",
            "forced_speaker_participant_id",
            "swap_roles",
            "prompt_entry_ids_json",
        ] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('conversation_turns') WHERE name = ?1",
                    [column],
                    |row| row.get(0),
                )
                .expect("column lookup");
            assert_eq!(present, 1, "missing final conversation column {column}");
        }
        for column in [
            "prompt_json",
            "prompt_provenance",
            "lorebooks_json",
            "lorebooks_provenance",
            "persona_json",
            "persona_provenance",
            "scene_json",
            "scene_provenance",
        ] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('conversation_settings') WHERE name = ?1",
                    [column],
                    |row| row.get(0),
                )
                .expect("settings column lookup");
            assert_eq!(present, 1, "missing final settings column {column}");
        }
        let present: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('turn_lorebooks') WHERE name = 'activated_entry_ids_json'",
                [],
                |row| row.get(0),
            )
            .expect("turn lorebook column lookup");
        assert_eq!(present, 1, "missing final turn lorebook column");
        let candidate_author: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('conversation_message_candidates') WHERE name = 'author_participant_id' AND \"notnull\" = 1",
                [],
                |row| row.get(0),
            )
            .expect("candidate author column");
        assert_eq!(candidate_author, 1);
        for column in ["origin_conversation_id", "origin_message_id"] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('conversations') WHERE name = ?1",
                    [column],
                    |row| row.get(0),
                )
                .expect("lineage column");
            assert_eq!(present, 1, "missing lineage column {column}");
        }
        for column in ["label", "label_updated_at"] {
            let present: i64 = connection.query_row(
                "SELECT count(*) FROM pragma_table_info('conversation_branches') WHERE name = ?1",
                [column],
                |row| row.get(0),
            ).expect("branch column");
            assert_eq!(present, 1, "missing branch column {column}");
        }
        for trigger in [
            "conversation_candidate_author_role",
            "conversation_candidate_author_immutable",
            "conversation_message_tombstone_final",
        ] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
                    [trigger],
                    |row| row.get(0),
                )
                .expect("trigger lookup");
            assert_eq!(present, 1, "missing conversation trigger {trigger}");
        }
        let operation_table: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'conversation_operations'",
                [],
                |row| row.get(0),
            )
            .expect("operation table sql");
        for kind in ["'interrupt'", "'flags'", "'rename'", "'resolve_speaker'"] {
            assert!(
                operation_table.contains(kind),
                "missing operation kind {kind}"
            );
        }
        let launch: (Option<String>, String, String, String) = connection
            .query_row(
                "SELECT author_note, author_note_provenance, memory_provenance, model_provenance FROM conversation_settings WHERE conversation_id = 'm8-settings-launch'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read canonical launch settings");
        assert_eq!(
            launch,
            (
                None,
                "launch_inherited".into(),
                "launch_inherited".into(),
                "disabled".into()
            )
        );
        let blank: (Option<String>, String) = connection
            .query_row(
                "SELECT author_note, author_note_provenance FROM conversation_settings WHERE conversation_id = 'm8-settings-blank'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read canonical blank settings");
        assert_eq!(blank, (None, "disabled".into()));
        let final_turn: (String, String, String) = connection
            .query_row(
                "SELECT status, target_kind, target_message_id FROM conversation_turns WHERE conversation_id = 'm8-settings-launch' AND id = 'm8-turn'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read final turn");
        assert_eq!(
            final_turn,
            (
                "created".into(),
                "new_assistant".into(),
                "m8-target-message".into()
            )
        );
        drop(connection);
        drop(database);
        Database::open(&path).expect("second reopen after final M8 migration");
        let tampered = rusqlite::Connection::open(&path).expect("reopen database");
        tampered
            .execute(
                "UPDATE schema_migrations SET checksum = 'tampered' WHERE id = 8",
                [],
            )
            .expect("tamper checksum");
        drop(tampered);
        assert!(matches!(
            Database::open(&path),
            Err(DatabaseError::MigrationChecksum { id: 8 })
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn source_document_catalog_round_trip_and_kind_guard() {
        let database = Database::open_in_memory().expect("database");
        let blob = MediaBlobRepository::register(&database, media_blob('d', MediaKind::Document))
            .expect("document blob");
        let blob = MediaBlobRepository::finalize_staged_to_ready(
            &database,
            blob.id,
            TimestampMillis::new(100),
        )
        .expect("ready document blob");
        let asset = media_asset(AssetId::new(), blob.id, AssetKind::SourceDocument);
        let stored =
            MediaAssetRepository::create(&database, asset.clone()).expect("document asset");
        assert_eq!(stored, asset);
        assert_eq!(
            MediaAssetRepository::get(&database, asset.id).expect("reload"),
            Some(asset)
        );
        assert!(
            MediaAssetRepository::create(
                &database,
                media_asset(AssetId::new(), blob.id, AssetKind::OtherImage)
            )
            .is_err()
        );
    }

    #[test]
    fn lorebook_feature_parameters_round_trip_and_validate() {
        use lettuce_models::ParameterOverride::Set;
        let database = Database::open_in_memory().expect("database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("account");
        let mut model = profile(account.id);
        let mut old = serde_json::to_value(&model.config).expect("config JSON");
        old.as_object_mut()
            .expect("object")
            .remove("feature_parameters");
        let decoded: ModelProfileConfig = serde_json::from_value(old).expect("old model config");
        assert_eq!(decoded.feature_parameters, Default::default());
        model
            .config
            .feature_parameters
            .lorebook_generator
            .parameters
            .temperature = Set(0.6);
        model
            .config
            .feature_parameters
            .lorebook_generator
            .parameters
            .max_output_tokens = Set(8192);
        let saved =
            ModelProfileRepository::upsert(&database, model, None).expect("save feature settings");
        assert_eq!(
            ModelProfileRepository::get(&database, saved.id).expect("reload"),
            Some(saved.clone())
        );
        let mut invalid = saved.clone();
        invalid
            .config
            .feature_parameters
            .lorebook_generator
            .parameters
            .top_p = Set(2.0);
        assert!(matches!(
            ModelProfileRepository::upsert(&database, invalid, Some(saved.revision)),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
        assert_eq!(
            ModelProfileRepository::get(&database, saved.id).expect("unchanged"),
            Some(saved)
        );
    }

    #[test]
    fn account_profile_and_default_obey_foreign_keys() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let profile = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("insert profile");

        let settings = GlobalSettingsStore::load(&database).expect("load settings");
        GlobalSettingsStore::save(
            &database,
            settings.settings,
            Some(profile.id),
            settings.revision,
        )
        .expect("select default");
        let settings = GlobalSettingsStore::load(&database).expect("reload settings");
        assert_eq!(
            GlobalSettingsStore::set_dynamic_memory_model_profile(
                &database,
                Some(ModelProfileId::new()),
                settings.revision,
            ),
            Err(GlobalSettingsStoreError::ModelProfileMissing)
        );
        assert_eq!(
            GlobalSettingsStore::set_group_speaker_model_profile(
                &database,
                Some(ModelProfileId::new()),
                settings.revision,
            ),
            Err(GlobalSettingsStoreError::ModelProfileMissing)
        );
        GlobalSettingsStore::set_dynamic_memory_model_profile(
            &database,
            Some(profile.id),
            settings.revision,
        )
        .expect("select dynamic memory model");
        let selected = GlobalSettingsStore::load(&database).expect("selected settings");
        let selected = GlobalSettingsStore::set_group_speaker_model_profile(
            &database,
            Some(profile.id),
            selected.revision,
        )
        .expect("select group speaker model");
        assert_eq!(
            GlobalSettingsStore::set_dynamic_memory_model_profile(
                &database,
                Some(profile.id),
                selected.revision,
            ),
            Ok(selected)
        );

        assert!(matches!(
            ProviderAccountRepository::delete(&database, account.id),
            Err(ModelRepositoryError::AccountInUse(ids)) if ids == vec![profile.id]
        ));
        ModelProfileRepository::delete_and_clear_default(&database, profile.id)
            .expect("delete profile");
        assert_eq!(
            (
                GlobalSettingsStore::load(&database)
                    .expect("load settings")
                    .default_model_profile_id,
                GlobalSettingsStore::load(&database)
                    .expect("load settings")
                    .dynamic_memory_model_profile_id,
                GlobalSettingsStore::load(&database)
                    .expect("load settings")
                    .group_speaker_model_profile_id,
            ),
            (None, None, None)
        );
        ProviderAccountRepository::delete(&database, account.id).expect("delete unused account");
    }

    #[test]
    fn model_deletion_clears_group_overrides_and_advances_each_group_revision() {
        let database = Database::open_in_memory().expect("database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("account");
        let first =
            ModelProfileRepository::upsert(&database, profile(account.id), None).expect("first");
        let mut second_input = profile(account.id);
        second_input.id = ModelProfileId::new();
        let second = ModelProfileRepository::upsert(&database, second_input, None).expect("second");
        let first_dependency = insert_group_model_reference(&database, first.id);
        let second_dependency = insert_group_model_reference(&database, second.id);
        ModelProfileRepository::delete_and_clear_default(&database, first.id)
            .expect("clear first override");
        ProviderAccountRepository::delete_with_profiles(&database, account.id)
            .expect("cascade second override");
        let connection = database.connection().expect("connection");
        for (group, character) in [first_dependency, second_dependency] {
            let (model, revision): (Option<String>, i64) = connection.query_row("SELECT m.model_profile_override_id,g.revision FROM group_members m JOIN groups g ON g.id=m.group_id WHERE m.group_id=?1 AND m.character_id=?2", rusqlite::params![group.to_string(), character.to_string()], |row| Ok((row.get(0)?, row.get(1)?))).expect("override");
            assert_eq!(model, None);
            assert_eq!(revision, 2);
        }
    }

    #[test]
    fn provider_round_trip_contains_references_but_not_secret_values() {
        let database = Database::open_in_memory().expect("open database");
        let expected = provider();
        let stored = ProviderAccountRepository::upsert(&database, expected.clone(), None)
            .expect("insert account");
        assert_eq!(stored, expected);

        let connection = database.connection().expect("database lock");
        let columns = connection
            .prepare("PRAGMA table_info(provider_accounts)")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .expect("inspect schema");
        let forbidden = [
            "api_key",
            "ciphertext",
            "nonce",
            "key_reference",
            "header_value",
        ];
        assert!(
            forbidden
                .iter()
                .all(|name| !columns.iter().any(|column| column == name))
        );
        assert!(columns.iter().any(|column| column == "api_key_secret_ref"));
        assert!(columns.iter().any(|column| column == "secret_owner_id"));
        drop(connection);

        let purpose = SecretPurpose::ProviderApiKey {
            owner: stored.secret_owner_id,
        };
        assert_eq!(
            purpose,
            SecretPurpose::ProviderApiKey {
                owner: expected.secret_owner_id
            }
        );

        assert!(matches!(
            ProviderAccountRepository::upsert(&database, expected, None),
            Err(ModelRepositoryError::AlreadyExists)
        ));
    }

    #[test]
    fn comfyui_workflows_round_trip_and_stay_bound_to_comfyui() {
        let database = Database::open_in_memory().expect("open database");
        let mut comfy = provider();
        comfy.provider_kind = "comfyui".into();
        comfy.protocol = ProviderProtocol::StableDiffusion;
        comfy.config = ProviderConfig::ComfyUi(lettuce_models::ComfyUiConfig {
            txt2img_workflow: Some("{\"3\":{\"inputs\":{\"text\":\"%PROMPT%\"}}}".into()),
            img2img_workflow: None,
        });
        let stored = ProviderAccountRepository::upsert(&database, comfy.clone(), None)
            .expect("insert comfyui account");
        assert_eq!(stored, comfy);
        assert_eq!(
            ProviderAccountRepository::get(&database, comfy.id).expect("read account"),
            Some(comfy)
        );

        let mut misbound = provider();
        misbound.config = ProviderConfig::ComfyUi(lettuce_models::ComfyUiConfig::default());
        assert!(ProviderAccountRepository::upsert(&database, misbound, None).is_err());
    }

    #[test]
    fn provider_secret_owner_is_unique_and_creation_only() {
        let database = Database::open_in_memory().expect("open database");
        let original =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");

        let mut duplicate = provider();
        duplicate.secret_owner_id = original.secret_owner_id;
        assert_eq!(
            ProviderAccountRepository::upsert(&database, duplicate, None),
            Err(ModelRepositoryError::AlreadyExists)
        );

        let mut same_owner = original.clone();
        same_owner.label = "Updated account".into();
        let updated =
            ProviderAccountRepository::upsert(&database, same_owner, Some(original.revision))
                .expect("same owner CAS update");
        assert_eq!(updated.secret_owner_id, original.secret_owner_id);
        assert_eq!(
            updated.revision,
            original.revision.next().expect("next revision")
        );

        let mut changed_owner = updated.clone();
        changed_owner.secret_owner_id = SecretOwnerId::new();
        changed_owner.label = "Must not write".into();
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, changed_owner, Some(updated.revision)),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
        assert_eq!(
            ProviderAccountRepository::get(&database, updated.id)
                .expect("read account")
                .expect("account exists"),
            updated
        );

        let mut stale = updated.clone();
        stale.label = "Stale write".into();
        assert_eq!(
            ProviderAccountRepository::upsert(&database, stale, Some(original.revision)),
            Err(ModelRepositoryError::StaleRevision)
        );
        assert_eq!(
            ProviderAccountRepository::get(&database, updated.id)
                .expect("read account")
                .expect("account exists"),
            updated
        );
    }

    #[test]
    fn provider_and_profile_config_documents_are_versioned() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let profile = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("insert profile");
        let connection = database.connection().expect("database lock");
        let provider_config: String = connection
            .query_row(
                "SELECT config_json FROM provider_accounts WHERE id=?1",
                [account.id.to_string()],
                |row| row.get(0),
            )
            .expect("provider config");
        let model_config: String = connection
            .query_row(
                "SELECT config_json FROM model_profiles WHERE id=?1",
                [profile.id.to_string()],
                |row| row.get(0),
            )
            .expect("model config");
        let provider_document: serde_json::Value =
            serde_json::from_str(&provider_config).expect("provider document");
        let model_document: serde_json::Value =
            serde_json::from_str(&model_config).expect("model document");
        assert_eq!(
            provider_document.get("format_version"),
            Some(&serde_json::Value::from(1))
        );
        assert_eq!(
            model_document.get("format_version"),
            Some(&serde_json::Value::from(1))
        );
    }

    #[test]
    fn typed_chat_parameters_and_capabilities_round_trip() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let mut authored = profile(account.id);
        authored.config.capabilities = ModelCapabilities::unknown(CapabilityEvidence {
            source: CapabilityEvidenceSource::Catalog,
            source_version: 1,
            observed_at: TimestampMillis::new(30),
        });
        let stored = ModelProfileRepository::upsert(&database, authored.clone(), None)
            .expect("insert profile");
        assert_eq!(stored.config, authored.config);
        assert_eq!(
            ModelProfileRepository::get(&database, stored.id)
                .expect("load profile")
                .expect("profile exists")
                .config,
            authored.config
        );
    }

    #[test]
    fn provider_config_corruption_is_rejected() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let corrupt_payloads = [
            r#"{"value":{"kind":"standard"}}"#,
            r#"{"format_version":99,"value":{"kind":"standard"}}"#,
            r#"{"format_version":1,"value":{"kind":"standard","extra":true}}"#,
            r#"{"format_version":1,"value":{"kind":"standard"},"extra":true}"#,
            "not json",
        ];
        for payload in corrupt_payloads {
            let connection = database.connection().expect("database lock");
            connection
                .execute(
                    "UPDATE provider_accounts SET config_json=?1 WHERE id=?2",
                    rusqlite::params![payload, account.id.to_string()],
                )
                .expect("corrupt provider config");
            drop(connection);
            assert!(matches!(
                ProviderAccountRepository::get(&database, account.id),
                Err(ModelRepositoryError::InvalidData { .. })
            ));
        }
    }

    #[test]
    fn provider_auth_metadata_is_validated_on_write_and_read() {
        let database = Database::open_in_memory().expect("open database");

        let mut header = provider();
        header.config = ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/chat".into(),
            models_path: Some("/models".into()),
            streaming: true,
            auth: CustomAuth::Header {
                name: HeaderName::new("X-API-Key").expect("header name"),
            },
            ..Default::default()
        });
        let stored = ProviderAccountRepository::upsert(&database, header.clone(), None)
            .expect("custom header account writes");
        assert_eq!(
            ProviderAccountRepository::get(&database, stored.id)
                .expect("read account")
                .expect("account exists")
                .config,
            header.config
        );

        let mut query = provider();
        query.config = ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/chat".into(),
            models_path: None,
            streaming: false,
            auth: CustomAuth::Query {
                name: QueryParameterName::new("api_key").expect("query name"),
            },
            ..Default::default()
        });
        assert!(ProviderAccountRepository::upsert(&database, query, None).is_ok());

        let mut none = provider();
        none.api_key_ref = None;
        none.config = ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/chat".into(),
            models_path: None,
            streaming: false,
            auth: CustomAuth::None,
            ..Default::default()
        });
        assert!(ProviderAccountRepository::upsert(&database, none, None).is_ok());

        for auth in [
            CustomAuth::Bearer,
            CustomAuth::Header {
                name: HeaderName::new("X-API-Key").expect("header name"),
            },
            CustomAuth::Query {
                name: QueryParameterName::new("api_key").expect("query name"),
            },
        ] {
            let mut keyless = provider();
            keyless.config = ProviderConfig::Custom(CustomProviderConfig {
                chat_path: "/chat".into(),
                models_path: None,
                streaming: false,
                auth,
                ..Default::default()
            });
            keyless.api_key_ref = None;
            assert!(ProviderAccountRepository::upsert(&database, keyless, None).is_ok());
        }

        let mut no_endpoint = provider();
        no_endpoint.endpoint = None;
        no_endpoint.config = ProviderConfig::Custom(CustomProviderConfig {
            chat_path: "/chat".into(),
            models_path: None,
            streaming: false,
            auth: CustomAuth::None,
            ..Default::default()
        });
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, no_endpoint, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));

        let mut duplicate_names = provider();
        duplicate_names.secret_headers = vec![
            SecretHeader {
                name: HeaderName::new("X-Debug").expect("header name"),
                secret_ref: SecretRef::new(),
            },
            SecretHeader {
                name: HeaderName::new("x-debug").expect("header name"),
                secret_ref: SecretRef::new(),
            },
        ];
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, duplicate_names, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));

        let mut duplicate_refs = provider();
        let duplicate_ref = SecretRef::new();
        duplicate_refs.secret_headers = vec![
            SecretHeader {
                name: HeaderName::new("X-One").expect("header name"),
                secret_ref: duplicate_ref,
            },
            SecretHeader {
                name: HeaderName::new("X-Two").expect("header name"),
                secret_ref: duplicate_ref,
            },
        ];
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, duplicate_refs, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));

        let mut reserved = provider();
        reserved.secret_headers = vec![SecretHeader {
            name: HeaderName::new("Content-Length").expect("header name"),
            secret_ref: SecretRef::new(),
        }];
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, reserved, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));

        let mut api_key_collision = provider();
        api_key_collision.secret_headers = vec![SecretHeader {
            name: HeaderName::new("X-Collision").expect("header name"),
            secret_ref: api_key_collision.api_key_ref.expect("api key ref"),
        }];
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, api_key_collision, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));

        let corrupt = provider();
        let stored = ProviderAccountRepository::upsert(&database, corrupt, None)
            .expect("insert read-corruption fixture");
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "UPDATE provider_accounts SET config_json=?1 WHERE id=?2",
                rusqlite::params![
                    r#"{"format_version":1,"value":{"kind":"custom","chat_path":"/chat","models_path":null,"streaming":false,"auth":{"query":{"name":"api&key"}}}}"#,
                    stored.id.to_string()
                ],
            )
            .expect("corrupt query name");
        drop(connection);
        assert!(matches!(
            ProviderAccountRepository::get(&database, stored.id),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
    }

    #[test]
    fn provider_secret_owner_corruption_is_rejected() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "UPDATE provider_accounts SET secret_owner_id='not-a-uuid' WHERE id=?1",
                [account.id.to_string()],
            )
            .expect("corrupt provider owner");
        drop(connection);
        assert!(matches!(
            ProviderAccountRepository::get(&database, account.id),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
    }

    #[test]
    fn provider_endpoint_corruption_is_rejected() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "UPDATE provider_accounts SET endpoint='https://user:canary-secret-value@example.invalid' WHERE id=?1",
                [account.id.to_string()],
            )
            .expect("corrupt provider endpoint");
        drop(connection);
        assert!(matches!(
            ProviderAccountRepository::get(&database, account.id),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
    }

    #[test]
    fn model_profile_config_corruption_is_rejected() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let model = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("insert profile");
        let corrupt_payloads = [
            r#"{"value":{"input_modalities":["text"],"output_modalities":["text"]}}"#,
            r#"{"format_version":99,"value":{"input_modalities":["text"],"output_modalities":["text"]}}"#,
            r#"{"format_version":1,"value":{"input_modalities":["text"],"output_modalities":["text"],"extra":true}}"#,
            r#"{"format_version":1,"value":{"input_modalities":["text"],"output_modalities":["text"]},"extra":true}"#,
            "not json",
        ];
        for payload in corrupt_payloads {
            let connection = database.connection().expect("database lock");
            connection
                .execute(
                    "UPDATE model_profiles SET config_json=?1 WHERE id=?2",
                    rusqlite::params![payload, model.id.to_string()],
                )
                .expect("corrupt model config");
            drop(connection);
            assert!(matches!(
                ModelProfileRepository::get(&database, model.id),
                Err(ModelRepositoryError::InvalidData { .. })
            ));
        }
    }

    #[test]
    fn slice_7c_fresh_sampler_seed_is_2048_and_empty_stays_empty() {
        use lettuce_models::GlobalModelSettingsRepository;
        let database = Database::open_in_memory().expect("database");
        let (layer, revision) = database.global_model_settings().expect("layer");
        assert_eq!(layer.chat_parameters.max_output_tokens, Some(2048));
        database
            .save_global_model_settings(Default::default(), revision, TimestampMillis::new(1))
            .expect("clear");
        assert!(
            database
                .global_model_settings()
                .expect("layer")
                .0
                .is_empty()
        );
    }

    #[test]
    fn global_settings_corruption_is_rejected() {
        let database = Database::open_in_memory().expect("open database");
        let corrupt_documents = [
            (
                99_i64,
                r#"{"pure_mode":"standard","analytics_enabled":true,"update_checks_enabled":true}"#,
            ),
            (
                1,
                r#"{"pure_mode":"standard","analytics_enabled":true,"update_checks_enabled":true,"extra":true}"#,
            ),
            (1, "not json"),
        ];
        for (format_version, payload) in corrupt_documents {
            let connection = database.connection().expect("database lock");
            connection
                .execute(
                    "UPDATE app_settings SET format_version=?1, payload_json=?2 WHERE id=1",
                    rusqlite::params![format_version, payload],
                )
                .expect("corrupt global settings");
            drop(connection);
            assert!(matches!(
                GlobalSettingsStore::load(&database),
                Err(GlobalSettingsStoreError::InvalidData { .. })
            ));
        }
    }

    #[test]
    fn settings_model_selections_are_cleared_with_their_model() {
        let database = Database::open_in_memory().expect("database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("account");
        let kept = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("kept model");
        let removed = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("removed model");
        let initial = GlobalSettingsStore::load(&database).expect("settings");
        assert_eq!(
            initial.settings.image_generation,
            lettuce_settings::ImageGenerationSettings::default()
        );
        let mut settings = initial.settings;
        settings.help_me_reply.model_profile_id = Some(removed.id);
        settings.lorebook_generator.selection.model_profile_id = Some(kept.id);
        settings.image_generation.avatar_model_profile_id = Some(removed.id);
        settings.image_generation.scene_writer_model_profile_id = Some(kept.id);
        settings.companion_soul_writer.fallback_model_profile_id = Some(removed.id);
        settings.creation_helper.model_profile_id = Some(kept.id);
        let saved = GlobalSettingsStore::save(&database, settings, None, initial.revision)
            .expect("save selections");
        ModelProfileRepository::delete_and_clear_default(&database, removed.id)
            .expect("delete model");
        let after = GlobalSettingsStore::load(&database).expect("reload");
        assert!(after.revision > saved.revision);
        assert_eq!(after.settings.help_me_reply.model_profile_id, None);
        assert_eq!(
            after.settings.image_generation.avatar_model_profile_id,
            None
        );
        assert_eq!(
            after
                .settings
                .companion_soul_writer
                .fallback_model_profile_id,
            None
        );
        assert_eq!(
            after.settings.creation_helper.model_profile_id,
            Some(kept.id)
        );
        assert_eq!(
            after.settings.lorebook_generator.selection.model_profile_id,
            Some(kept.id)
        );
        assert_eq!(
            after
                .settings
                .image_generation
                .scene_writer_model_profile_id,
            Some(kept.id)
        );
        ProviderAccountRepository::delete_with_profiles(&database, account.id)
            .expect("delete account");
        let after = GlobalSettingsStore::load(&database).expect("reload");
        assert!(
            after
                .settings
                .selected_model_profiles()
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn synced_settings_and_model_deletes_never_leave_payload_selections_dangling() {
        let database = Database::open_in_memory().expect("database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("account");
        let model =
            ModelProfileRepository::upsert(&database, profile(account.id), None).expect("model");
        let initial = GlobalSettingsStore::load(&database).expect("settings");
        let mut settings = initial.settings;
        settings.image_generation.scene_model_profile_id = Some(model.id);
        GlobalSettingsStore::save(&database, settings, None, initial.revision)
            .expect("save selection");
        {
            let connection = database.connection().expect("connection");
            assert!(
                crate::sync_delete_model_profile(
                    &connection,
                    &model.id.to_string(),
                    TimestampMillis::new(50)
                )
                .expect("sync delete")
            );
        }
        assert_eq!(
            GlobalSettingsStore::load(&database)
                .expect("reload")
                .settings
                .image_generation
                .scene_model_profile_id,
            None
        );
        let connection = database.connection().expect("connection");
        let mut snapshot = crate::sync_load_app_settings(&connection).expect("snapshot");
        snapshot.settings.image_generation.avatar_model_profile_id = Some(model.id);
        snapshot.settings.help_me_reply.model_profile_id = Some(model.id);
        crate::sync_write_app_settings(&connection, &snapshot).expect("sync write");
        let written = crate::sync_load_app_settings(&connection).expect("written");
        assert!(
            written
                .settings
                .selected_model_profiles()
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn generator_settings_round_trip_with_global_revision_cas() {
        let database = Database::open_in_memory().expect("database");
        let initial = GlobalSettingsStore::load(&database).expect("settings");
        let mut settings = initial.settings;
        settings.lorebook_generator.default_target_count = Some(20);
        settings.lorebook_generator.max_output_tokens = Some(8192);
        settings.lorebook_generator.selection.planner_prompt_id =
            Some(lettuce_types::PromptDocumentId::new());
        let saved = GlobalSettingsStore::save(&database, settings.clone(), None, initial.revision)
            .expect("save generator settings");
        assert_eq!(
            GlobalSettingsStore::load(&database).expect("reload settings"),
            saved
        );
        assert_eq!(saved.settings, settings);
        assert_eq!(
            GlobalSettingsStore::save(&database, settings, None, initial.revision),
            Err(GlobalSettingsStoreError::StaleRevision)
        );
    }

    #[test]
    fn lorebook_scan_depth_saves_inside_its_range_and_rejects_the_rest() {
        let database = Database::open_in_memory().expect("database");
        let initial = GlobalSettingsStore::load(&database).expect("settings");
        assert_eq!(initial.settings.lorebook_scan_depth, 10);
        for depth in [0, 21] {
            let mut settings = initial.settings.clone();
            settings.lorebook_scan_depth = depth;
            assert!(matches!(
                GlobalSettingsStore::save(&database, settings, None, initial.revision),
                Err(GlobalSettingsStoreError::InvalidData { .. })
            ));
        }
        let mut settings = initial.settings;
        settings.lorebook_scan_depth = 20;
        let saved = GlobalSettingsStore::save(&database, settings, None, initial.revision)
            .expect("save scan depth");
        assert_eq!(
            GlobalSettingsStore::load(&database)
                .expect("reload settings")
                .settings
                .lorebook_scan_depth,
            20
        );
        assert_eq!(saved.settings.lorebook_scan_depth, 20);
    }

    #[test]
    fn group_dynamic_memory_override_round_trips_and_inherits_when_absent() {
        let database = Database::open_in_memory().expect("database");
        let initial = GlobalSettingsStore::load(&database).expect("settings");
        assert_eq!(initial.settings.group_dynamic_memory, None);
        assert_eq!(
            initial.settings.effective_group_dynamic_memory(),
            &initial.settings.dynamic_memory
        );
        let mut settings = initial.settings;
        let mut group_policy = settings.dynamic_memory.clone();
        group_policy.max_entries = 29;
        group_policy.retrieval_limit = 7;
        settings.group_dynamic_memory = Some(group_policy.clone());

        let saved = GlobalSettingsStore::save(
            &database,
            settings,
            initial.default_model_profile_id,
            initial.revision,
        )
        .expect("save group dynamic memory override");
        let reopened = GlobalSettingsStore::load(&database).expect("reload settings");

        assert_eq!(reopened, saved);
        assert_eq!(
            reopened.settings.effective_group_dynamic_memory(),
            &group_policy
        );
    }

    #[test]
    fn missing_account_and_invalid_domain_values_are_distinct() {
        let database = Database::open_in_memory().expect("open database");
        let missing = ProviderAccountId::new();
        assert_eq!(
            ModelProfileRepository::upsert(&database, profile(missing), None),
            Err(ModelRepositoryError::AccountMissing)
        );

        let mut invalid = provider();
        invalid.provider_kind = "  ".into();
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, invalid, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
        let mut invalid = provider();
        invalid.provider_kind = "x".repeat(129);
        assert!(matches!(
            ProviderAccountRepository::upsert(&database, invalid, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
        for endpoint in [
            "https://user:password@example.invalid",
            "https://example.invalid/api?token=canary-secret-value",
            "https://example.invalid/api#fragment",
            "ftp://example.invalid/api",
        ] {
            let mut invalid = provider();
            invalid.endpoint = Some(endpoint.into());
            assert!(
                matches!(
                    ProviderAccountRepository::upsert(&database, invalid, None),
                    Err(ModelRepositoryError::InvalidData { .. })
                ),
                "endpoint should be rejected: {endpoint}"
            );
        }
        let mut invalid_profile = profile(missing);
        invalid_profile.config.capabilities.format_version = 0;
        assert!(matches!(
            ModelProfileRepository::upsert(&database, invalid_profile, None),
            Err(ModelRepositoryError::InvalidData { .. })
        ));
    }

    #[test]
    fn account_and_profiles_are_deleted_atomically() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let profile = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("insert profile");
        let settings = GlobalSettingsStore::load(&database).expect("load settings");
        GlobalSettingsStore::save(
            &database,
            settings.settings,
            Some(profile.id),
            settings.revision,
        )
        .expect("select profile");

        ProviderAccountRepository::delete_with_profiles(&database, account.id)
            .expect("delete graph");
        assert_eq!(
            ProviderAccountRepository::get(&database, account.id).expect("read account"),
            None
        );
        assert_eq!(
            ModelProfileRepository::get(&database, profile.id).expect("read profile"),
            None
        );
        assert_eq!(
            GlobalSettingsStore::load(&database)
                .expect("load settings")
                .default_model_profile_id,
            None
        );
    }

    #[test]
    fn account_graph_delete_rolls_back_after_profile_delete_failure() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let profile = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("insert profile");
        let settings = GlobalSettingsStore::load(&database).expect("load settings");
        GlobalSettingsStore::save(
            &database,
            settings.settings,
            Some(profile.id),
            settings.revision,
        )
        .expect("select default");
        let settings_before = GlobalSettingsStore::load(&database).expect("load settings");

        assert!(matches!(
            database
                .delete_with_profiles_inner(account.id, DeleteFailurePoint::AfterProfilesDelete,),
            Err(ModelRepositoryError::Storage { .. })
        ));
        assert_eq!(
            ProviderAccountRepository::get(&database, account.id),
            Ok(Some(account))
        );
        assert_eq!(
            ModelProfileRepository::get(&database, profile.id),
            Ok(Some(profile))
        );
        assert_eq!(GlobalSettingsStore::load(&database), Ok(settings_before));
    }

    #[test]
    fn profile_delete_rolls_back_after_profile_delete_failure() {
        let database = Database::open_in_memory().expect("open database");
        let account =
            ProviderAccountRepository::upsert(&database, provider(), None).expect("insert account");
        let profile = ModelProfileRepository::upsert(&database, profile(account.id), None)
            .expect("insert profile");
        let settings = GlobalSettingsStore::load(&database).expect("load settings");
        GlobalSettingsStore::save(
            &database,
            settings.settings,
            Some(profile.id),
            settings.revision,
        )
        .expect("select default");
        let settings_before = GlobalSettingsStore::load(&database).expect("load settings");

        assert!(matches!(database.delete_and_clear_default_inner(
                profile.id,
                DeleteFailurePoint::AfterProfileDelete,
            ), Err(ModelRepositoryError::Storage { .. })));
        assert_eq!(
            ProviderAccountRepository::get(&database, account.id),
            Ok(Some(account))
        );
        assert_eq!(
            ModelProfileRepository::get(&database, profile.id),
            Ok(Some(profile))
        );
        assert_eq!(GlobalSettingsStore::load(&database), Ok(settings_before));
    }

    #[test]
    fn media_registration_deduplicates_content() {
        let database = Database::open_in_memory().expect("open database");
        let hash = ContentHash::parse("ab".repeat(32)).expect("valid hash");
        let first = MediaBlob {
            id: MediaBlobId::new(),
            content_hash: hash.clone(),
            kind: MediaKind::Image,
            mime_type: "image/webp".into(),
            byte_size: 42,
            width: Some(4),
            height: Some(5),
            duration_ms: None,
            validation_version: 1,
            state: BlobState::Staged,
            created_at: TimestampMillis::new(30),
            updated_at: TimestampMillis::new(30),
        };
        let stored =
            MediaBlobRepository::register(&database, first.clone()).expect("register first");
        let mut duplicate = first;
        duplicate.id = MediaBlobId::new();
        duplicate.state = BlobState::Staged;
        duplicate.created_at = TimestampMillis::new(31);
        duplicate.updated_at = TimestampMillis::new(32);
        let deduplicated =
            MediaBlobRepository::register(&database, duplicate).expect("register duplicate");
        assert_eq!(deduplicated.id, stored.id);
        assert_eq!(deduplicated.state, stored.state);
        assert_eq!(deduplicated.created_at, stored.created_at);
        assert_eq!(deduplicated.updated_at, stored.updated_at);
        assert_eq!(
            MediaBlobRepository::find_by_hash(&database, &hash)
                .expect("find blob")
                .map(|blob| blob.id),
            Some(stored.id)
        );

        let collision = MediaBlob {
            id: stored.id,
            content_hash: ContentHash::parse("cd".repeat(32)).expect("valid hash"),
            kind: MediaKind::Image,
            mime_type: "image/png".into(),
            byte_size: 99,
            width: Some(2),
            height: Some(2),
            duration_ms: None,
            validation_version: 1,
            state: BlobState::Staged,
            created_at: TimestampMillis::new(31),
            updated_at: TimestampMillis::new(31),
        };
        assert!(matches!(
            MediaBlobRepository::register(&database, collision),
            Err(lettuce_media::MediaBlobRepositoryError::InvalidData { .. })
        ));
    }

    #[test]
    fn media_blob_registration_rejects_invalid_metadata_and_each_immutable_conflict() {
        let database = Database::open_in_memory().expect("open database");
        let mut ready = media_blob('0', MediaKind::Image);
        ready.state = BlobState::Ready;
        assert!(matches!(
            MediaBlobRepository::register(&database, ready),
            Err(lettuce_media::MediaBlobRepositoryError::InvalidState { .. })
        ));
        let invalids = [
            {
                let mut blob = media_blob('a', MediaKind::Image);
                blob.mime_type = "  ".into();
                blob
            },
            {
                let mut blob = media_blob('b', MediaKind::Image);
                blob.mime_type = "image/\u{01}".into();
                blob
            },
            {
                let mut blob = media_blob('c', MediaKind::Image);
                blob.validation_version = 0;
                blob
            },
            {
                let mut blob = media_blob('d', MediaKind::Image);
                blob.byte_size = u64::MAX;
                blob
            },
            {
                let mut blob = media_blob('e', MediaKind::Image);
                blob.width = Some(10);
                blob
            },
        ];
        for blob in invalids {
            assert!(matches!(
                MediaBlobRepository::register(&database, blob),
                Err(lettuce_media::MediaBlobRepositoryError::InvalidData { .. })
            ));
        }

        let first = MediaBlobRepository::register(&database, media_blob('f', MediaKind::Image))
            .expect("register immutable blob");
        let mut conflicts = Vec::new();
        let mut kind = first.clone();
        kind.id = MediaBlobId::new();
        kind.kind = MediaKind::Audio;
        conflicts.push(kind);
        let mut mime = first.clone();
        mime.id = MediaBlobId::new();
        mime.mime_type = "image/png".into();
        conflicts.push(mime);
        let mut size = first.clone();
        size.id = MediaBlobId::new();
        size.byte_size += 1;
        conflicts.push(size);
        let mut width = first.clone();
        width.id = MediaBlobId::new();
        width.width = Some(2);
        width.height = Some(2);
        conflicts.push(width);
        let mut duration = first.clone();
        duration.id = MediaBlobId::new();
        duration.duration_ms = Some(2);
        conflicts.push(duration);
        let mut version = first.clone();
        version.id = MediaBlobId::new();
        version.validation_version = 2;
        conflicts.push(version);
        for conflict in conflicts {
            assert!(matches!(
                MediaBlobRepository::register(&database, conflict),
                Err(lettuce_media::MediaBlobRepositoryError::InvalidData { .. })
            ));
        }

        let mut same_id_different_hash = first.clone();
        same_id_different_hash.content_hash = ContentHash::parse("0".repeat(64)).expect("hash");
        assert!(matches!(
            MediaBlobRepository::register(&database, same_id_different_hash),
            Err(lettuce_media::MediaBlobRepositoryError::InvalidData { .. })
        ));
    }

    #[test]
    fn media_assets_round_trip_share_blobs_and_distinguish_create_errors() {
        let database = Database::open_in_memory().expect("open database");
        let blob = ready_blob(&database, '1', MediaKind::Image);
        let first = media_asset(AssetId::new(), blob.id, AssetKind::Illustration);
        let second = media_asset(AssetId::new(), blob.id, AssetKind::AvatarOriginal);
        assert_eq!(
            MediaAssetRepository::create(&database, first.clone()).expect("create first"),
            first
        );
        assert_eq!(
            MediaAssetRepository::create(&database, second.clone()).expect("create second"),
            second
        );
        assert_eq!(
            MediaAssetRepository::get(&database, first.id),
            Ok(Some(first.clone()))
        );
        assert_eq!(
            MediaAssetRepository::get(&database, second.id),
            Ok(Some(second.clone()))
        );
        assert_eq!(
            MediaAssetRepository::create(&database, first),
            Err(MediaAssetRepositoryError::AlreadyExists)
        );

        let missing = media_asset(AssetId::new(), MediaBlobId::new(), AssetKind::Illustration);
        assert_eq!(
            MediaAssetRepository::create(&database, missing),
            Err(MediaAssetRepositoryError::BlobMissing)
        );
        let wrong_kind = media_asset(AssetId::new(), blob.id, AssetKind::MessageAudio);
        assert!(matches!(
            MediaAssetRepository::create(&database, wrong_kind),
            Err(MediaAssetRepositoryError::InvalidData { .. })
        ));
    }

    #[test]
    fn media_asset_creation_rejects_staged_blobs_until_finalized() {
        let database = Database::open_in_memory().expect("open database");
        let staged = MediaBlobRepository::register(&database, media_blob('7', MediaKind::Image))
            .expect("register staged blob");
        assert_eq!(
            MediaAssetRepository::create(
                &database,
                media_asset(AssetId::new(), staged.id, AssetKind::Illustration),
            ),
            Err(MediaAssetRepositoryError::BlobNotReady)
        );
        let ready =
            MediaBlobRepository::finalize_staged_to_ready(&database, staged.id, staged.updated_at)
                .expect("finalize blob");
        MediaAssetRepository::create(
            &database,
            media_asset(AssetId::new(), ready.id, AssetKind::Illustration),
        )
        .expect("create ready asset");
    }

    #[test]
    fn transcription_reference_protects_expired_audio_from_gc_candidates() {
        use lettuce_jobs::{JobKind, JobSpec, JobSubject, OutcomeRef, ResourceClass, SubjectKind};
        use lettuce_speech::{
            AsrModelDescriptor, AsrModelId, TranscriptionOptions, TranscriptionRequest,
        };
        let database = Database::open_in_memory().expect("database");
        let blob = ready_blob(&database, 'a', MediaKind::Audio);
        let mut asset = media_asset(AssetId::new(), blob.id, AssetKind::OtherAudio);
        asset.retention = RetentionClass::Temporary {
            expires_at: TimestampMillis::new(100),
        };
        let asset = MediaAssetRepository::create(&database, asset).expect("asset");
        let id = lettuce_types::RequestId::new();
        let request = TranscriptionRequest {
            retain_audio: false,
            id,
            audio_asset_id: Some(asset.id),
            model: AsrModelDescriptor::local(
                AsrModelId::new("base").expect("model"),
                ContentHash::parse("0".repeat(64)).expect("hash"),
                false,
            ),
            options: TranscriptionOptions::default(),
            created_at: TimestampMillis::new(20),
        };
        let spec = JobSpec::new(
            JobKind::SpeechTranscribe,
            JobSubject::new(SubjectKind::SpeechRequest, id.to_string()).expect("subject"),
            OutcomeRef::Request(id),
        )
        .with_resources(vec![ResourceClass::Cpu]);
        database
            .admit_speech_transcription(
                spec,
                "queued-recording",
                "digest",
                &serde_json::json!({"kind":"speech_transcribe"}),
                request,
            )
            .expect("admit");
        database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO media_gc_candidates(asset_id,queued_at) VALUES (?1,100)",
                [asset.id.to_string()],
            )
            .expect("queue collection");
        assert!(
            database
                .collect_media_garbage(TimestampMillis::new(25 * 60 * 60 * 1000))
                .expect("gc")
                .is_empty()
        );
        assert_eq!(
            MediaAssetRepository::get(&database, asset.id).expect("asset"),
            Some(asset)
        );
    }

    #[test]
    fn transcription_terminal_release_is_atomic_and_startup_interruption_retains_expiring_audio() {
        use lettuce_jobs::{
            CancellationPolicy, JobKind, JobMutation, JobSpec, JobState, JobStore, JobSubject,
            OutcomeRef, RecoveryPolicy, ResourceAvailability, SubjectKind, WorkerId,
        };
        use lettuce_speech::{
            AsrModelDescriptor, AsrModelId, TranscriptionOptions, TranscriptionRepository,
            TranscriptionRequest,
        };
        let database = Database::open_in_memory().expect("database");
        let now = lettuce_jobs::Clock::now(&lettuce_jobs::SystemClock).get();
        let nullable: i64 = database.connection().expect("connection").query_row("SELECT \"notnull\" FROM pragma_table_info('speech_transcriptions') WHERE name='audio_asset_id'", [], |row| row.get(0)).expect("nullable input schema");
        assert_eq!(nullable, 0);
        let blob = ready_blob(&database, 'b', MediaKind::Audio);
        let mut asset = media_asset(AssetId::new(), blob.id, AssetKind::OtherAudio);
        asset.retention = RetentionClass::Temporary {
            expires_at: TimestampMillis::new(now + 100),
        };
        let asset = MediaAssetRepository::create(&database, asset).expect("asset");
        let id = lettuce_types::RequestId::new();
        let request = TranscriptionRequest {
            retain_audio: false,
            id,
            audio_asset_id: Some(asset.id),
            model: AsrModelDescriptor::local(
                AsrModelId::new("base").expect("model"),
                ContentHash::parse("0".repeat(64)).expect("hash"),
                false,
            ),
            options: TranscriptionOptions::default(),
            created_at: TimestampMillis::new(now),
        };
        let spec = JobSpec::new(
            JobKind::SpeechTranscribe,
            JobSubject::new(SubjectKind::SpeechRequest, id.to_string()).expect("subject"),
            OutcomeRef::Request(id),
        )
        .with_resources(vec![lettuce_jobs::ResourceClass::Cpu])
        .with_policies(
            RecoveryPolicy::MarkInterrupted,
            CancellationPolicy::Cooperative,
        );
        let job = database
            .admit_speech_transcription(
                spec,
                "interrupted-recording",
                "digest",
                &serde_json::json!({"kind":"speech_transcribe"}),
                request,
            )
            .expect("admit");
        let claim = database
            .claim(
                job.id,
                WorkerId::new(),
                job.updated_at,
                std::time::Duration::from_secs(60),
                &ResourceAvailability::all(),
            )
            .expect("claim")
            .expect("claimed");
        database
            .append_and_transition(JobMutation::Start {
                claim: claim.claim.clone(),
                at: job.updated_at,
            })
            .expect("start");
        database.connection().expect("connection").execute_batch("CREATE TRIGGER refuse_test_release BEFORE UPDATE OF audio_asset_id ON speech_transcriptions BEGIN SELECT RAISE(ABORT,'injected release failure'); END;").expect("inject");
        assert!(
            database
                .orphaned_claims(TimestampMillis::new(now + 1), 100)
                .is_err()
        );
        assert_eq!(
            JobStore::get(&database, job.id)
                .expect("job")
                .expect("exists")
                .state,
            JobState::Running
        );
        assert_eq!(
            TranscriptionRepository::get(&database, job.id)
                .expect("record")
                .request
                .audio_asset_id,
            Some(asset.id)
        );
        database
            .connection()
            .expect("connection")
            .execute_batch("DROP TRIGGER refuse_test_release")
            .expect("remove injection");
        database
            .orphaned_claims(TimestampMillis::new(now + 1), 100)
            .expect("startup orphan recovery");
        assert_eq!(
            JobStore::get(&database, job.id)
                .expect("job")
                .expect("exists")
                .state,
            JobState::Interrupted
        );
        assert!(
            TranscriptionRepository::get(&database, job.id)
                .expect("record")
                .request
                .audio_asset_id
                .is_none()
        );
        assert!(
            database
                .collect_media_garbage(TimestampMillis::new(now + 1))
                .expect("before expiry")
                .is_empty()
        );
        assert!(
            MediaAssetRepository::get(&database, asset.id)
                .expect("asset")
                .is_some()
        );
        assert_eq!(
            database
                .collect_media_garbage(TimestampMillis::new(now + 101))
                .expect("expiry")
                .len(),
            1
        );
        assert!(
            MediaAssetRepository::get(&database, asset.id)
                .expect("asset")
                .is_none()
        );
    }

    #[test]
    fn media_asset_retention_cas_and_expiry_representation_are_atomic() {
        let database = Database::open_in_memory().expect("open database");
        let blob = ready_blob(&database, '2', MediaKind::Image);
        let asset = MediaAssetRepository::create(
            &database,
            media_asset(AssetId::new(), blob.id, AssetKind::Illustration),
        )
        .expect("create asset");
        let temporary = MediaAssetRepository::update_retention(
            &database,
            asset.id,
            asset.revision,
            RetentionClass::Temporary {
                expires_at: TimestampMillis::new(42),
            },
            TimestampMillis::new(30),
        )
        .expect("temporary update");
        assert_eq!(temporary.revision, Revision::new(2));
        assert_eq!(
            temporary.retention.expires_at(),
            Some(TimestampMillis::new(42))
        );
        assert_eq!(temporary.updated_at, TimestampMillis::new(30));
        let persistent = MediaAssetRepository::update_retention(
            &database,
            asset.id,
            temporary.revision,
            RetentionClass::Persistent,
            TimestampMillis::new(31),
        )
        .expect("persistent update");
        assert_eq!(persistent.revision, Revision::new(3));
        assert_eq!(persistent.retention.expires_at(), None);
        assert_eq!(
            MediaAssetRepository::update_retention(
                &database,
                asset.id,
                temporary.revision,
                RetentionClass::Library,
                TimestampMillis::new(32),
            ),
            Err(MediaAssetRepositoryError::StaleRevision)
        );
        assert_eq!(
            MediaAssetRepository::update_retention(
                &database,
                AssetId::new(),
                Revision::INITIAL,
                RetentionClass::Library,
                TimestampMillis::new(32),
            ),
            Err(MediaAssetRepositoryError::NotFound)
        );
    }

    #[test]
    fn failed_m2_write_rolls_back_without_changing_asset_revision() {
        let database = Database::open_in_memory().expect("open database");
        let blob = ready_blob(&database, '6', MediaKind::Image);
        let asset = MediaAssetRepository::create(
            &database,
            media_asset(AssetId::new(), blob.id, AssetKind::Illustration),
        )
        .expect("create asset");
        {
            let connection = database.connection().expect("database lock");
            connection
                .execute_batch(
                    "CREATE TRIGGER fail_asset_retention BEFORE UPDATE OF retention ON media_assets WHEN NEW.retention = 'temporary' BEGIN SELECT RAISE(ABORT, 'test rollback'); END;",
                )
                .expect("install failure trigger");
        }
        assert!(matches!(
            MediaAssetRepository::update_retention(
                &database,
                asset.id,
                asset.revision,
                RetentionClass::Temporary {
                    expires_at: TimestampMillis::new(99),
                },
                TimestampMillis::new(40),
            ),
            Err(MediaAssetRepositoryError::Storage { .. })
        ));
        assert_eq!(
            MediaAssetRepository::get(&database, asset.id),
            Ok(Some(asset))
        );
    }

    #[test]
    fn library_keyset_pagination_is_deterministic_and_cursor_is_strict() {
        let database = Database::open_in_memory().expect("open database");
        let blob = ready_blob(&database, '3', MediaKind::Image);
        let mut ids = (0..5).map(|_| AssetId::new()).collect::<Vec<_>>();
        ids.sort();
        for id in ids.iter().copied() {
            let mut asset = media_asset(id, blob.id, AssetKind::Illustration);
            asset.updated_at = TimestampMillis::new(100);
            MediaAssetRepository::create(&database, asset).expect("create library asset");
        }

        let first = MediaAssetRepository::list_library(
            &database,
            PageRequest {
                cursor: None,
                limit: PageLimit::new(2),
            },
        )
        .expect("first page");
        assert_eq!(
            first.items.iter().map(|asset| asset.id).collect::<Vec<_>>(),
            ids[..2].to_vec()
        );
        let second = MediaAssetRepository::list_library(
            &database,
            PageRequest {
                cursor: first.next_cursor.clone(),
                limit: PageLimit::new(2),
            },
        )
        .expect("second page");
        assert_eq!(
            second
                .items
                .iter()
                .map(|asset| asset.id)
                .collect::<Vec<_>>(),
            ids[2..4].to_vec()
        );
        let third = MediaAssetRepository::list_library(
            &database,
            PageRequest {
                cursor: second.next_cursor,
                limit: PageLimit::new(2),
            },
        )
        .expect("third page");
        assert_eq!(
            third.items.iter().map(|asset| asset.id).collect::<Vec<_>>(),
            ids[4..].to_vec()
        );
        assert!(third.next_cursor.is_none());

        for document in [
            serde_json::json!({"format_version": 1, "updated_at": 100, "id": "bad"}),
            serde_json::json!({"format_version": 2, "updated_at": 100, "id": ids[0].to_string()}),
            serde_json::json!({"format_version": 1, "updated_at": 100, "id": ids[0].to_string(), "extra": true}),
        ] {
            let cursor = hex_encode(&serde_json::to_vec(&document).expect("cursor json"));
            assert!(matches!(
                MediaAssetRepository::list_library(
                    &database,
                    PageRequest {
                        cursor: Some(cursor),
                        limit: PageLimit::new(2),
                    },
                ),
                Err(MediaAssetRepositoryError::InvalidData { .. })
            ));
        }
    }

    #[test]
    fn asset_provenance_corruption_is_rejected_strictly() {
        let database = Database::open_in_memory().expect("open database");
        let blob = ready_blob(&database, '4', MediaKind::Image);
        let asset = MediaAssetRepository::create(
            &database,
            media_asset(AssetId::new(), blob.id, AssetKind::Illustration),
        )
        .expect("create asset");
        for payload in [
            "not json".to_owned(),
            r#"{"format_version":2}"#.to_owned(),
            r#"{"format_version":1,"source_label":null,"source_uri_redacted":null,"producing_job_id":null,"model_profile_id":null,"imported_format":null,"extra":true}"#.to_owned(),
        ] {
            let connection = database.connection().expect("database lock");
            connection
                .execute(
                    "UPDATE media_assets SET provenance_json=?1 WHERE id=?2",
                    rusqlite::params![payload, asset.id.to_string()],
                )
                .expect("corrupt provenance");
            drop(connection);
            assert!(matches!(MediaAssetRepository::get(&database, asset.id), Err(MediaAssetRepositoryError::InvalidData { .. })));
        }
    }

    #[test]
    fn media_asset_sql_checks_and_integrity_constraints_hold() {
        let database = Database::open_in_memory().expect("open database");
        let blob = MediaBlobRepository::register(&database, media_blob('5', MediaKind::Image))
            .expect("register blob");
        let blob =
            MediaBlobRepository::finalize_staged_to_ready(&database, blob.id, blob.updated_at)
                .expect("ready blob");
        let connection = database.connection().expect("database lock");
        let insert = |blob_id: &str,
                      blob_kind: &str,
                      kind: &str,
                      retention: &str,
                      expires_at: Option<i64>| {
            connection.execute(
                "INSERT INTO media_assets (id, blob_id, blob_kind, kind, origin, retention, expires_at, provenance_json, revision, created_at, updated_at) VALUES (?1,?2,?3,?4,'upload',?5,?6,?7,1,1,1)",
                rusqlite::params![
                    AssetId::new().to_string(), blob_id, blob_kind, kind, retention, expires_at,
                    serde_json::to_string(&AssetProvenanceV1::default()).expect("provenance")
                ],
            )
        };
        assert!(
            insert(
                &blob.id.to_string(),
                "audio",
                "illustration",
                "library",
                None
            )
            .is_err()
        );
        assert!(
            insert(
                &blob.id.to_string(),
                "audio",
                "message_audio",
                "library",
                None
            )
            .is_err()
        );
        assert!(
            insert(
                &blob.id.to_string(),
                "image",
                "message_audio",
                "library",
                None
            )
            .is_err()
        );
        assert!(
            insert(
                &MediaBlobId::new().to_string(),
                "image",
                "illustration",
                "library",
                None
            )
            .is_err()
        );
        assert!(
            insert(
                &blob.id.to_string(),
                "image",
                "illustration",
                "temporary",
                None
            )
            .is_err()
        );
        assert!(
            insert(
                &blob.id.to_string(),
                "image",
                "illustration",
                "library",
                Some(1)
            )
            .is_err()
        );
        insert(
            &blob.id.to_string(),
            "image",
            "illustration",
            "library",
            None,
        )
        .expect("insert valid asset");
        assert!(matches!(
            connection.execute("DELETE FROM media_blobs WHERE id=?1", [blob.id.to_string()]),
            Err(rusqlite::Error::SqliteFailure(_, _))
        ));
        let foreign_key_violations: i64 = connection
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .expect("foreign key check");
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("integrity check");
        assert_eq!(foreign_key_violations, 0);
        assert_eq!(integrity, "ok");
    }

    #[test]
    fn existing_m1_file_is_upgraded_to_m2_without_losing_legacy_blob_metadata() {
        let path = std::env::temp_dir().join(format!("lettuce-m1-{}.db", MediaBlobId::new()));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open m1 file");
            super::configure(&connection, false).expect("configure m1 file");
            apply_migrations(&mut connection, &[super::MIGRATION_1]).expect("apply m1");
            connection
                .execute(
                    "INSERT INTO media_blobs (id, content_hash, kind, mime_type, byte_size, width, height, duration_ms, validation_version, state, created_at, updated_at) VALUES (?1,?2,'image','image/webm; codecs=opus',10,NULL,NULL,17,1,'ready',1,2)",
                    rusqlite::params![
                        MediaBlobId::new().to_string(),
                        "9".repeat(64)
                    ],
                )
                .expect("insert legacy blob");
        }
        let database = Database::open(&path).expect("upgrade m1 file");
        let blob = MediaBlobRepository::find_by_hash(
            &database,
            &ContentHash::parse("9".repeat(64)).expect("hash"),
        )
        .expect("read upgraded blob")
        .expect("legacy blob exists");
        assert_eq!(blob.width, None);
        assert_eq!(blob.height, None);
        assert_eq!(blob.duration_ms, Some(17));
        assert_eq!(blob.mime_type, "image/webm; codecs=opus");
        let connection = database.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        drop(connection);
        drop(database);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn concurrent_open_upgrades_a_pre_m5_file_once() {
        let path =
            std::env::temp_dir().join(format!("lettuce-pre-m5-race-{}.db", MediaBlobId::new()));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open pre-M5 file");
            super::configure(&connection, true).expect("configure pre-M5 file");
            apply_migrations(
                &mut connection,
                &[
                    super::MIGRATION_1,
                    super::MIGRATION_2,
                    super::MIGRATION_3,
                    super::MIGRATION_4,
                ],
            )
            .expect("create pre-M5 schema");
        }

        let barrier = Arc::new(Barrier::new(3));
        let first_barrier = Arc::clone(&barrier);
        let first_path = path.clone();
        let first = thread::spawn(move || {
            first_barrier.wait();
            Database::open(first_path)
        });
        let second_barrier = Arc::clone(&barrier);
        let second_path = path.clone();
        let second = thread::spawn(move || {
            second_barrier.wait();
            Database::open(second_path)
        });
        barrier.wait();

        first
            .join()
            .expect("first upgrade thread")
            .expect("open upgraded database");
        second
            .join()
            .expect("second upgrade thread")
            .expect("open upgraded database");
        let database = Database::open(&path).expect("reopen upgraded file");
        let connection = database.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        drop(connection);
        drop(database);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn m4_file_upgrades_to_m5_group_schema_exactly_once() {
        let path =
            std::env::temp_dir().join(format!("lettuce-m4-upgrade-{}.db", MediaBlobId::new()));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open m4 file");
            super::configure(&connection, true).expect("configure m4 file");
            apply_migrations(
                &mut connection,
                &[
                    super::MIGRATION_1,
                    super::MIGRATION_2,
                    super::MIGRATION_3,
                    super::MIGRATION_4,
                ],
            )
            .expect("apply m1-m4");
        }
        let database = Database::open(&path).expect("upgrade m4 file");
        let connection = database.connection().expect("database lock");
        let migration_count: i64 = connection
            .query_row("SELECT count(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("migration count");
        assert_eq!(
            migration_count,
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        for table in [
            "groups",
            "group_members",
            "group_presentation_asset_refs",
            "group_starting_scenes",
            "group_scene_variants",
            "group_scene_assets",
        ] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("table lookup");
            assert_eq!(present, 1, "missing table {table}");
        }
        drop(connection);
        drop(database);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn m5_file_upgrades_to_m6_context_schema_exactly_once_and_checksums() {
        let path =
            std::env::temp_dir().join(format!("lettuce-m5-context-{}.db", MediaBlobId::new()));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open m5 file");
            super::configure(&connection, true).expect("configure m5 file");
            apply_migrations(
                &mut connection,
                &[
                    super::MIGRATION_1,
                    super::MIGRATION_2,
                    super::MIGRATION_3,
                    super::MIGRATION_4,
                    super::MIGRATION_5,
                ],
            )
            .expect("apply m1-m5");
        }
        let database = Database::open(&path).expect("upgrade m5 file");
        let connection = database.connection().expect("database lock");
        let count: i64 = connection
            .query_row("SELECT count(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("migration count");
        assert_eq!(
            count,
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        for table in [
            "prompt_documents",
            "prompt_entries",
            "lorebooks",
            "lorebook_entries",
            "character_lorebook_bindings",
            "persona_lorebook_bindings",
            "group_lorebook_bindings",
        ] {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("table lookup");
            assert_eq!(present, 1, "missing table {table}");
        }
        drop(connection);
        drop(database);
        let reopened = Database::open(&path).expect("reopen m6 file");
        let connection = reopened.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        drop(connection);
        drop(reopened);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn m6_file_upgrades_to_m7_builtin_entry_identity_schema_exactly_once() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-m6-entry-identity-{}.db",
            MediaBlobId::new()
        ));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open m6 file");
            super::configure(&connection, true).expect("configure m6 file");
            apply_migrations(
                &mut connection,
                &[
                    super::MIGRATION_1,
                    super::MIGRATION_2,
                    super::MIGRATION_3,
                    super::MIGRATION_4,
                    super::MIGRATION_5,
                    super::MIGRATION_6,
                ],
            )
            .expect("apply m1-m6");
        }
        let database = Database::open(&path).expect("upgrade m6 file");
        let connection = database.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        let column: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('prompt_entries') WHERE name='built_in_entry_key'",
                [],
                |row| row.get(0),
            )
            .expect("entry key column");
        assert_eq!(column, 1);
        let index: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type='index' AND name='prompt_entries_built_in_key_idx'",
                [],
                |row| row.get(0),
            )
            .expect("entry key index");
        assert_eq!(index, 1);
        drop(connection);
        drop(database);
        let reopened = Database::open(&path).expect("reopen m7 file");
        let connection = reopened.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        drop(connection);
        drop(reopened);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn concurrent_open_upgrades_a_pre_m6_file_once() {
        let path =
            std::env::temp_dir().join(format!("lettuce-pre-m6-race-{}.db", MediaBlobId::new()));
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open pre-M6 file");
            super::configure(&connection, true).expect("configure pre-M6 file");
            apply_migrations(
                &mut connection,
                &[
                    super::MIGRATION_1,
                    super::MIGRATION_2,
                    super::MIGRATION_3,
                    super::MIGRATION_4,
                    super::MIGRATION_5,
                ],
            )
            .expect("create pre-M6 schema");
        }
        let barrier = Arc::new(Barrier::new(3));
        let first_barrier = Arc::clone(&barrier);
        let first_path = path.clone();
        let first = thread::spawn(move || {
            first_barrier.wait();
            Database::open(first_path)
        });
        let second_barrier = Arc::clone(&barrier);
        let second_path = path.clone();
        let second = thread::spawn(move || {
            second_barrier.wait();
            Database::open(second_path)
        });
        barrier.wait();
        first
            .join()
            .expect("first upgrade")
            .expect("open upgraded database");
        second
            .join()
            .expect("second upgrade")
            .expect("open upgraded database");
        let database = Database::open(&path).expect("reopen upgraded file");
        let connection = database.connection().expect("database lock");
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .expect("migration count"),
            i64::try_from(super::MIGRATIONS.len()).expect("migration count")
        );
        drop(connection);
        drop(database);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn separate_database_handles_race_safe_blob_registration_and_asset_creation() {
        let path = std::env::temp_dir().join(format!("lettuce-race-{}.db", MediaBlobId::new()));
        let setup = Database::open(&path).expect("open race database");
        let blob = media_blob('a', MediaKind::Image);
        let asset_id = AssetId::new();
        drop(setup);

        let first = Database::open(&path).expect("open first handle");
        let second = Database::open(&path).expect("open second handle");
        let barrier = Arc::new(Barrier::new(2));
        let first_barrier = Arc::clone(&barrier);
        let first_blob = blob.clone();
        let first_thread = thread::spawn(move || {
            first_barrier.wait();
            MediaBlobRepository::register(&first, first_blob)
        });
        let second_barrier = Arc::clone(&barrier);
        let second_thread = thread::spawn(move || {
            second_barrier.wait();
            MediaBlobRepository::register(&second, blob)
        });
        let first_blob = first_thread.join().expect("first registration thread");
        let second_blob = second_thread.join().expect("second registration thread");
        let first_blob = first_blob.expect("first registration");
        let second_blob = second_blob.expect("second registration");
        assert_eq!(first_blob.id, second_blob.id);
        let finalizer = Database::open(&path).expect("open finalizer");
        let first_blob = MediaBlobRepository::finalize_staged_to_ready(
            &finalizer,
            first_blob.id,
            first_blob.updated_at,
        )
        .expect("ready blob");
        drop(finalizer);

        let conflict_path = path.clone();
        let first = Database::open(&conflict_path).expect("open conflict first handle");
        let second = Database::open(&conflict_path).expect("open conflict second handle");
        let barrier = Arc::new(Barrier::new(2));
        let conflicting_first = media_blob('b', MediaKind::Image);
        let mut conflicting_second = conflicting_first.clone();
        conflicting_second.id = MediaBlobId::new();
        conflicting_second.mime_type = "image/png".into();
        let first_barrier = Arc::clone(&barrier);
        let first_thread = thread::spawn(move || {
            first_barrier.wait();
            MediaBlobRepository::register(&first, conflicting_first)
        });
        let second_barrier = Arc::clone(&barrier);
        let second_thread = thread::spawn(move || {
            second_barrier.wait();
            MediaBlobRepository::register(&second, conflicting_second)
        });
        let conflict_outcomes = [
            first_thread.join().expect("first conflict thread"),
            second_thread.join().expect("second conflict thread"),
        ];
        assert_eq!(
            conflict_outcomes
                .iter()
                .filter(|result| result.is_ok())
                .count(),
            1
        );
        assert_eq!(
            conflict_outcomes
                .iter()
                .filter(|result| {
                    matches!(
                        **result,
                        Err(lettuce_media::MediaBlobRepositoryError::InvalidData { .. })
                    )
                })
                .count(),
            1
        );

        let first = Database::open(&path).expect("reopen first handle");
        let second = Database::open(&path).expect("reopen second handle");
        let barrier = Arc::new(Barrier::new(2));
        let first_barrier = Arc::clone(&barrier);
        let first_asset = media_asset(asset_id, first_blob.id, AssetKind::Illustration);
        let second_asset = first_asset.clone();
        let first_thread = thread::spawn(move || {
            first_barrier.wait();
            MediaAssetRepository::create(&first, first_asset)
        });
        let second_barrier = Arc::clone(&barrier);
        let second_thread = thread::spawn(move || {
            second_barrier.wait();
            MediaAssetRepository::create(&second, second_asset)
        });
        let outcomes = [
            first_thread.join().expect("first asset thread"),
            second_thread.join().expect("second asset thread"),
        ];
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| { **result == Err(MediaAssetRepositoryError::AlreadyExists) })
                .count(),
            1
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn generic_api_receipts_have_versioned_immutable_results_and_unrestricted_commands() {
        let database = Database::open_in_memory().expect("database");
        let connection = database.connection().expect("connection");
        connection.execute("INSERT INTO api_operation_receipts(command,client_operation_id,request_digest,result_json,committed_at) VALUES ('future_character_create','key','digest','{\"format_version\":2,\"value\":{\"id\":\"created\"}}',1)", []).expect("future commands are accepted");
        assert!(connection.execute("UPDATE api_operation_receipts SET result_json='{\"format_version\":2,\"value\":null}'", []).is_err());
        for (command, key, digest, result) in [
            (
                " ",
                "key",
                "digest",
                "{\"format_version\":2,\"value\":null}",
            ),
            (
                "new",
                " ",
                "digest",
                "{\"format_version\":2,\"value\":null}",
            ),
            ("new", "key", " ", "{\"format_version\":2,\"value\":null}"),
            (
                "new",
                "key",
                "digest",
                "{\"format_version\":1,\"value\":null}",
            ),
            ("new", "key", "digest", "not json"),
        ] {
            assert!(
                connection
                    .execute(
                        "INSERT INTO api_operation_receipts VALUES (?1,?2,?3,?4,1)",
                        rusqlite::params![command, key, digest, result]
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn database_enables_foreign_keys_and_has_expected_tables() {
        let database = Database::open_in_memory().expect("open database");
        let connection = database.connection().expect("database lock");
        let foreign_keys: u8 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("foreign key pragma");
        assert_eq!(foreign_keys, 1);
        let tables = connection
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .expect("list tables");
        assert_eq!(
            tables,
            vec![
                "api_operation_receipts",
                "app_settings",
                "app_usage_days",
                "asr_corrections",
                "asr_ignored_suggestions",
                "asr_vocabulary_terms",
                "asr_voice_examples",
                "audio_providers",
                "backup_restore_admissions",
                "backups_index",
                "candidate_media_refs",
                "character_lorebook_bindings",
                "character_media",
                "character_presentation_asset_refs",
                "characters",
                "companion_consolidation_runs",
                "companion_continuity_episodes",
                "companion_growth_runs",
                "companion_message_effects",
                "companion_scheduled_notes",
                "companion_session_states",
                "companion_soul_apply_receipts",
                "companion_soul_fact_sources",
                "companion_soul_fact_supersedes",
                "companion_soul_facts",
                "companion_soul_states",
                "companion_soul_writer_runs",
                "conversation_branches",
                "conversation_changes",
                "conversation_initial_message_origins",
                "conversation_launch_intents",
                "conversation_memory_spaces",
                "conversation_message_candidates",
                "conversation_message_revisions",
                "conversation_message_scene_sources",
                "conversation_messages",
                "conversation_operations",
                "conversation_outbox",
                "conversation_participants",
                "conversation_replay_artifacts",
                "conversation_settings",
                "conversation_snapshot_artifacts",
                "conversation_snapshot_refs",
                "conversation_starters",
                "conversation_turns",
                "conversation_usage_refs",
                "conversations",
                "creation_admitted_tool_calls",
                "creation_apply_receipts",
                "creation_character_apply_receipts",
                "creation_generated_images",
                "creation_inference_attempts",
                "creation_inference_rounds",
                "creation_lorebook_apply_receipts",
                "creation_lorebook_entry_runs",
                "creation_lorebook_keyword_runs",
                "creation_proposals",
                "creation_staged_lorebook_project_sources",
                "creation_staged_lorebook_projects",
                "creation_staged_lorebook_runs",
                "creation_staged_lorebook_sources",
                "creation_staged_lorebook_writer_runs",
                "creation_turns",
                "creation_workflows",
                "creator_saved_versions",
                "device_settings",
                "device_ui_state",
                "discovered_tts_voices",
                "dynamic_memory_admitted_tool_calls",
                "dynamic_memory_background_round_settlements",
                "dynamic_memory_background_tool_results",
                "dynamic_memory_changed_items",
                "dynamic_memory_cycle_reverts",
                "dynamic_memory_duplicate_consolidations",
                "dynamic_memory_inference_rounds",
                "dynamic_memory_pending_approvals",
                "dynamic_memory_pending_suffix_rewinds",
                "dynamic_memory_run_attempts",
                "dynamic_memory_run_source_messages",
                "dynamic_memory_runs",
                "dynamic_memory_suffix_rewinds",
                "dynamic_memory_summary_checkpoints",
                "generation_attempts",
                "generation_checkpoints",
                "generation_initial_dispatches",
                "generation_initial_replay_refs",
                "generation_speaker_dispatches",
                "group_companion_memory_spaces",
                "group_lorebook_bindings",
                "group_members",
                "group_presentation_asset_refs",
                "group_scene_assets",
                "group_scene_variants",
                "group_scheduled_notes",
                "group_starting_scenes",
                "groups",
                "hugging_face_job_refusals",
                "image_generation_outputs",
                "image_generations",
                "image_loras",
                "installed_whisper_models",
                "job_changes",
                "job_details",
                "job_events",
                "job_inference_usage",
                "job_operations",
                "job_usage_costs",
                "jobs",
                "legacy_import_asr_results",
                "legacy_import_assignments",
                "legacy_import_media_completions",
                "legacy_import_preserved_rows",
                "legacy_import_provider_model_results",
                "legacy_import_results",
                "legacy_import_runs",
                "legacy_import_secret_completions",
                "legacy_import_skips",
                "legacy_import_stage_results",
                "legacy_usage_records",
                "llama_runtime_reports",
                "llm_generation_metrics",
                "local_model_jobs",
                "local_model_operations",
                "lorebook_entries",
                "lorebooks",
                "media_assets",
                "media_blobs",
                "media_gc_candidates",
                "memory_changes",
                "memory_embedding_projections",
                "memory_error_dismissals",
                "memory_inherited_summaries",
                "memory_inherited_summary_source_messages",
                "memory_items",
                "memory_manual_edits",
                "memory_retrieval_accesses",
                "memory_spaces",
                "memory_summaries",
                "memory_summary_source_messages",
                "memory_summary_unit_embeddings",
                "memory_summary_unit_inputs",
                "memory_summary_units",
                "memory_synced_cursors",
                "message_signals",
                "model_changes",
                "model_profiles",
                "persona_defaults",
                "persona_lorebook_bindings",
                "persona_media",
                "personas",
                "playground_history",
                "playground_history_images",
                "prompt_documents",
                "prompt_entries",
                "provider_accounts",
                "provider_quota_warnings",
                "provider_secret_gc",
                "purge_authorizations",
                "purge_notices",
                "purge_queue",
                "purge_rejournals",
                "revision_media_refs",
                "scene_assets",
                "scene_image_follow_ups",
                "scene_variants",
                "scenes",
                "schema_migrations",
                "speech_syntheses",
                "speech_transcriptions",
                "sqlite_sequence",
                "starter_messages",
                "sync_carried_conflicts",
                "sync_change_frontiers",
                "sync_changes",
                "sync_conflicts",
                "sync_conversation_forks",
                "sync_conversation_marks",
                "sync_deferred_changes",
                "sync_deleted_entities",
                "sync_frontiers",
                "sync_incoming_batches",
                "sync_incoming_changes",
                "sync_journal_format",
                "sync_local_state",
                "sync_peer_frontiers",
                "sync_secret_versions",
                "tool_executions",
                "turn_lorebooks",
                "usage_costs",
                "usage_events",
                "usage_tombstones",
                "user_voices",
            ]
        );
    }

    #[test]
    fn group_schema_enforces_composite_graph_and_image_foreign_keys() {
        let database = Database::open_in_memory().expect("open database");
        let audio_blob = ready_blob(&database, 'b', MediaKind::Audio);
        let audio_asset_id = AssetId::new();
        MediaAssetRepository::create(
            &database,
            media_asset(audio_asset_id, audio_blob.id, AssetKind::OtherAudio),
        )
        .expect("create audio asset");

        let group_one = lettuce_types::GroupId::new().to_string();
        let group_two = lettuce_types::GroupId::new().to_string();
        let scene_one = lettuce_types::SceneId::new().to_string();
        let scene_two = lettuce_types::SceneId::new().to_string();
        let variant_two = lettuce_types::SceneVariantId::new().to_string();
        let mut connection = database.connection().expect("database lock");
        for group_id in [&group_one, &group_two] {
            connection
                .execute(
                    "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,background_blob_kind,revision,created_at,updated_at) VALUES (?1,'active','Cast','cast','conversation','inherit','llm','manual',0,'{}','image',1,1,1)",
                    [group_id],
                )
                .expect("insert group fixture");
        }
        for (group_id, scene_id) in [(&group_one, &scene_one), (&group_two, &scene_two)] {
            connection
                .execute(
                    "INSERT INTO group_starting_scenes (group_id,id,status,ordinal,content_json,revision,created_at,updated_at) VALUES (?1,?2,'active',0,'{}',1,1,1)",
                    rusqlite::params![group_id, scene_id],
                )
                .expect("insert scene fixture");
        }
        let image_blob = MediaBlobId::new().to_string();
        let image_asset = AssetId::new().to_string();
        connection
            .execute(
                "INSERT INTO media_blobs (id,content_hash,kind,mime_type,byte_size,width,height,validation_version,state,created_at,updated_at) VALUES (?1,?2,'image','image/png',1,1,1,1,'ready',1,1)",
                rusqlite::params![image_blob, "a".repeat(64)],
            )
            .expect("insert image blob");
        connection
            .execute(
                "INSERT INTO media_assets (id,blob_id,blob_kind,kind,origin,retention,provenance_json,revision,created_at,updated_at) VALUES (?1,?2,'image','illustration','upload','library','{}',1,1,1)",
                rusqlite::params![image_asset, image_blob],
            )
            .expect("insert image asset");
        connection
            .execute(
                "INSERT INTO group_presentation_asset_refs (group_id,asset_id,blob_kind) VALUES (?1,?2,'image')",
                rusqlite::params![group_one, image_asset],
            )
            .expect("insert image reference");
        assert!(
            connection
                .execute(
                    "DELETE FROM media_assets WHERE id=?1",
                    [image_asset.as_str()],
                )
                .is_err()
        );

        assert!(connection
            .execute(
                "INSERT INTO group_scene_variants (group_id,id,scene_id,ordinal,content_json,revision,created_at,updated_at) VALUES (?1,?2,?3,0,'{}',1,1,1)",
                rusqlite::params![group_one, lettuce_types::SceneVariantId::new().to_string(), scene_two],
            )
            .is_err());
        connection
            .execute(
                "INSERT INTO group_scene_variants (group_id,id,scene_id,ordinal,content_json,revision,created_at,updated_at) VALUES (?1,?2,?3,0,'{}',1,1,1)",
                rusqlite::params![group_two, variant_two, scene_two],
            )
            .expect("insert valid variant fixture");
        assert!(connection
            .execute(
                "INSERT INTO group_presentation_asset_refs (group_id,asset_id,blob_kind) VALUES (?1,?2,'image')",
                rusqlite::params![group_one, audio_asset_id.to_string()],
            )
            .is_err());
        assert!(connection
            .execute(
                "INSERT INTO group_scene_assets (group_id,scene_id,id,asset_id,blob_kind,slot,ordinal) VALUES (?1,?2,?3,?4,'image','inline',0)",
                rusqlite::params![
                    group_one,
                    scene_one,
                    lettuce_types::SceneAssetLinkId::new().to_string(),
                    audio_asset_id.to_string(),
                ],
            )
            .is_err());

        let selected = connection
            .transaction()
            .expect("start selected-variant transaction");
        selected
            .execute(
                "UPDATE group_starting_scenes SET selected_variant_id=?1 WHERE group_id=?2 AND id=?3",
                rusqlite::params![variant_two, group_one, scene_one],
            )
            .expect("write cross-group selected variant");
        assert!(selected.commit().is_err());

        let starting = connection
            .transaction()
            .expect("start starting-scene transaction");
        starting
            .execute(
                "UPDATE groups SET starting_scene_id=?1 WHERE id=?2",
                rusqlite::params![scene_two, group_one],
            )
            .expect("write cross-group starting scene");
        assert!(starting.commit().is_err());
    }
}

#[cfg(test)]
mod database_file_tests;

mod backup_index;

pub use backup_index::BackupIndexRecord;

#[cfg(test)]
mod entity_import_tests;

pub use catalog::creation_adapter::{
    CreatorDialogue, CreatorGeneratedImage, CreatorUserEdit, CreatorWorkspace,
    NewCreatorGeneratedImage,
};
