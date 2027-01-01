use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

use lettuce_database::Database;
use lettuce_media::LocalMediaBlobStore;
use lettuce_platform::{FilesystemAuthority, ManagedRoot, PlatformError};
use lettuce_settings::{SecretPurpose, SecretRef, SecretStore};
use lettuce_transfer::{
    BackupRestoreAdmission, BackupRestoreAdmissionRepository, BackupRestoreAdmissionRequest,
    BackupRestoreWorkspace, LegacyImportAssignment, LegacyImportRunStatus,
};
use lettuce_types::{LegacyImportRunId, OperationId, TimestampMillis};

use crate::{
    AppBackend, AppDatabaseLocation, AppDatabaseLocationError, DATABASE_EXTENSION,
    LegacyDatabaseImportPlan,
};

#[derive(Debug)]
pub struct LegacyRestoreReceipt {
    pub warnings: Vec<lettuce_transfer::LegacyBackupWarning>,
    pub database_path: PathBuf,
    pub previous_database_path: PathBuf,
    pub run_id: LegacyImportRunId,
    pub admission: Option<BackupRestoreAdmission>,
}

#[derive(Debug, thiserror::Error)]
pub enum LegacyRestoreError {
    #[error("legacy restore was cancelled")]
    Cancelled,
    #[error("legacy restore API operation failed")]
    Api(lettuce_contracts::ApiError),
    #[error("legacy backup could not be decoded: {0:?}")]
    Inventory(lettuce_transfer::LegacyBackupInventoryError),
    #[error("legacy backup could not be planned: {0:?}")]
    Compatibility(lettuce_transfer::LegacyBackupCompatibilityError),
    #[error("legacy app data could not be planned: {0:?}")]
    Plan(crate::LegacyDatabaseImportPlanError),
    #[error("legacy backup could not be staged: {0:?}")]
    Workspace(lettuce_transfer::BackupRestoreWorkspaceError),
    #[error("restore admission is invalid: {0:?}")]
    Admission(lettuce_transfer::BackupRestoreAdmissionError),
    #[error("database location is unavailable: {0:?}")]
    Location(AppDatabaseLocationError),
    #[error("restore target database already exists")]
    TargetExists,
    #[error("restore target directory is unavailable")]
    TargetDirectory,
    #[error("restore database could not be opened: {0:?}")]
    Open(crate::AppInitializationError),
    #[error("restore database is unavailable: {0:?}")]
    Database(lettuce_database::DatabaseError),
    #[error("media store is unavailable: {0:?}")]
    MediaStore(PlatformError),
    #[error("legacy import stage {stage} failed: {detail}")]
    Stage { stage: &'static str, detail: String },
    #[error("legacy import did not complete")]
    Incomplete,
}

fn stage<E: fmt::Debug>(name: &'static str) -> impl FnOnce(E) -> LegacyRestoreError {
    move |error| LegacyRestoreError::Stage {
        stage: name,
        detail: format!("{error:?}"),
    }
}

/// Replaces the app data with a legacy source; a legacy source never imports
/// alongside existing data. The whole legacy import chain runs into a new
/// database file; only a completed run switches the active database, and the
/// previous file is never deleted. Provider and audio secrets use references
/// unique to the import run, so a failed attempt deletes them again and a
/// successful one never shares a record with the previous database.
pub struct LegacyRestoreCoordinator<'a, S: ?Sized> {
    location: &'a AppDatabaseLocation,
    authority: &'a FilesystemAuthority,
    workspace_root: &'a Path,
    secrets: &'a S,
    progress: Option<&'a (dyn Fn(u64, u64) -> Result<(), LegacyRestoreError> + Send + Sync)>,
}

impl<S: ?Sized> fmt::Debug for LegacyRestoreCoordinator<'_, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LegacyRestoreCoordinator")
            .finish_non_exhaustive()
    }
}

type LegacyRestoreCheck<'a> = dyn Fn(
        &str,
        Option<(
            &lettuce_database::Database,
            &Path,
            &[lettuce_transfer::LegacyBackupWarning],
        )>,
    ) -> Result<(), LegacyRestoreError>
    + Send
    + Sync
    + 'a;

impl<'a, S: SecretStore + ?Sized> LegacyRestoreCoordinator<'a, S> {
    #[must_use]
    pub const fn new(
        location: &'a AppDatabaseLocation,
        authority: &'a FilesystemAuthority,
        workspace_root: &'a Path,
        secrets: &'a S,
    ) -> Self {
        Self {
            location,
            authority,
            workspace_root,
            secrets,
            progress: None,
        }
    }

    pub(crate) fn with_progress(
        mut self,
        progress: &'a (dyn Fn(u64, u64) -> Result<(), LegacyRestoreError> + Send + Sync),
    ) -> Self {
        self.progress = Some(progress);
        self
    }

    fn report_progress(&self, completed: u64) -> Result<(), LegacyRestoreError> {
        if let Some(progress) = self.progress {
            progress(completed, 20)?;
        }
        Ok(())
    }

    /// Replaces the app data with a version-1 legacy backup archive.
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn restore_backup(
        &self,
        restore_id: OperationId,
        backup: impl lettuce_transfer::BackupSource + 'static,
        password: &str,
        restored_at: TimestampMillis,
    ) -> Result<LegacyRestoreReceipt, LegacyRestoreError> {
        self.restore_backup_controlled(restore_id, backup, password, restored_at, &|_, _| Ok(()))
            .await
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn restore_backup_controlled(
        &self,
        restore_id: OperationId,
        backup: impl lettuce_transfer::BackupSource + 'static,
        password: &str,
        restored_at: TimestampMillis,
        check: &LegacyRestoreCheck<'_>,
    ) -> Result<LegacyRestoreReceipt, LegacyRestoreError> {
        check("decode", None)?;
        let inventory = lettuce_transfer::decode_legacy_backup_inventory(backup, password)
            .map_err(LegacyRestoreError::Inventory)?;
        let compatibility =
            lettuce_transfer::plan_legacy_backup_recovering(|| Ok(inventory.clone()))
                .map_err(LegacyRestoreError::Compatibility)?;
        drop(inventory);
        check("stage", None)?;
        let staging =
            BackupRestoreWorkspace::open(self.workspace_root.join(restore_id.to_string()))
                .and_then(|workspace| workspace.stage_legacy(&compatibility))
                .map_err(LegacyRestoreError::Workspace)?;
        let admission = lettuce_transfer::legacy_backup_restore_admission(
            restore_id,
            &compatibility,
            &staging,
            restored_at,
        )
        .map_err(LegacyRestoreError::Admission)?;
        let plan = compatibility.legacy_import_plan();
        self.replace_controlled(
            &LegacyDatabaseImportPlan {
                compatibility,
                plan,
                preserved: Vec::new(),
                message_conflicts: Vec::new(),
            },
            None,
            Some(admission),
            restored_at,
            check,
        )
        .await
    }

    /// Replaces the app data with a live legacy app data directory.
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn restore_database(
        &self,
        app_data_dir: &Path,
        restored_at: TimestampMillis,
    ) -> Result<LegacyRestoreReceipt, LegacyRestoreError> {
        self.restore_database_controlled(app_data_dir, restored_at, &|_, _| Ok(()))
            .await
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn restore_database_controlled(
        &self,
        app_data_dir: &Path,
        restored_at: TimestampMillis,
        check: &LegacyRestoreCheck<'_>,
    ) -> Result<LegacyRestoreReceipt, LegacyRestoreError> {
        check("decode", None)?;
        let import =
            crate::plan_legacy_database_import(app_data_dir).map_err(LegacyRestoreError::Plan)?;
        check("stage", None)?;
        self.replace_controlled(
            &import,
            Some(&app_data_dir.join("lettuce")),
            None,
            restored_at,
            check,
        )
        .await
    }

    #[cfg(test)]
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub(crate) async fn replace(
        &self,
        import: &LegacyDatabaseImportPlan,
        storage_root: Option<&Path>,
        admission: Option<BackupRestoreAdmissionRequest>,
        restored_at: TimestampMillis,
    ) -> Result<LegacyRestoreReceipt, LegacyRestoreError> {
        self.replace_controlled(import, storage_root, admission, restored_at, &|_, _| Ok(()))
            .await
    }

    async fn replace_controlled(
        &self,
        import: &LegacyDatabaseImportPlan,
        storage_root: Option<&Path>,
        admission: Option<BackupRestoreAdmissionRequest>,
        restored_at: TimestampMillis,
        check: &LegacyRestoreCheck<'_>,
    ) -> Result<LegacyRestoreReceipt, LegacyRestoreError> {
        let lifecycle = self
            .location
            .file_lifecycle()
            .await
            .map_err(LegacyRestoreError::Location)?;
        let previous_database_path = self
            .location
            .active_path()
            .map_err(LegacyRestoreError::Location)?;
        let mut warnings = import.compatibility.warnings().to_vec();
        warnings.extend(lettuce_transfer::legacy_left_out_warnings(&import.plan));
        let name = format!("{}{DATABASE_EXTENSION}", OperationId::new());
        let database_path = self
            .location
            .database_path(&name)
            .map_err(LegacyRestoreError::Location)?;
        if database_path
            .try_exists()
            .map_err(|_| LegacyRestoreError::TargetDirectory)?
        {
            return Err(LegacyRestoreError::TargetExists);
        }
        std::fs::create_dir_all(
            database_path
                .parent()
                .ok_or(LegacyRestoreError::TargetDirectory)?,
        )
        .map_err(|_| LegacyRestoreError::TargetDirectory)?;
        check("write", None)?;
        lifecycle
            .begin_file(&name, crate::DatabaseFileKind::LegacyRestore, restored_at)
            .map_err(LegacyRestoreError::Location)?;
        let backend =
            AppBackend::open(&database_path, restored_at).map_err(LegacyRestoreError::Open)?;
        let run_id = LegacyImportRunId::new();
        let mut written = Vec::new();
        let outcome = async {
            self.import(
                &backend,
                &database_path,
                import,
                storage_root,
                run_id,
                restored_at,
                &mut written,
            )
            .await?;
            check("verify", None)?;
            let mut verified = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
                backend.database(),
            )
            .map_err(stage("verify"))?;
            lettuce_transfer::canonicalize_and_validate(&mut verified).map_err(stage("verify"))?;
            check("switch", None)?;
            lifecycle
                .prepare_cutover(&name, restored_at)
                .map_err(LegacyRestoreError::Location)?;
            if previous_database_path
                .try_exists()
                .map_err(|_| LegacyRestoreError::TargetDirectory)?
            {
                backend
                    .database()
                    .carry_device_local_state_from(&previous_database_path)
                    .map_err(LegacyRestoreError::Database)?;
            }
            let admission = admission
                .map(|request| backend.database().admit_backup_restore(request))
                .transpose()
                .map_err(LegacyRestoreError::Admission)?;
            check(
                "switch",
                Some((backend.database(), &database_path, &warnings)),
            )?;
            lifecycle
                .finish_cutover(&name)
                .map_err(LegacyRestoreError::Location)?;
            Ok(admission)
        }
        .await;
        drop(backend);
        let admission = match outcome {
            Ok(admission) => admission,
            Err(error) => {
                lifecycle
                    .recover_reset_preparation()
                    .map_err(LegacyRestoreError::Location)?;
                if self
                    .location
                    .active_path()
                    .is_ok_and(|active| active != database_path)
                {
                    for (reference, purpose) in written {
                        let _ = self.secrets.delete(&reference, &purpose, None).await;
                    }
                }
                return Err(error);
            }
        };
        Ok(LegacyRestoreReceipt {
            warnings,
            database_path,
            previous_database_path,
            run_id,
            admission,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn import(
        &self,
        backend: &AppBackend,
        database_path: &Path,
        import: &LegacyDatabaseImportPlan,
        storage_root: Option<&Path>,
        run_id: LegacyImportRunId,
        at: TimestampMillis,
        written: &mut Vec<(SecretRef, SecretPurpose)>,
    ) -> Result<(), LegacyRestoreError> {
        let source = &import.compatibility;
        let plan = &import.plan;
        let admission = backend
            .legacy_import_admission()
            .admit(run_id, &source.database_inventory(), plan, at)
            .map_err(stage("admission"))?;
        self.report_progress(1)?;
        backend
            .database()
            .record_legacy_preserved_rows(run_id, &import.preserved)
            .map_err(stage("preserved legacy rows"))?;
        self.report_progress(2)?;
        let owners = admission
            .assignments
            .iter()
            .filter_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderAccount {
                    legacy_id,
                    secret_owner_id,
                    ..
                } => Some((*legacy_id, *secret_owner_id)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        written.extend(
            admission
                .assignments
                .iter()
                .filter_map(|assignment| match assignment {
                    LegacyImportAssignment::ProviderSecret {
                        source,
                        destination_ref,
                    } => owners.get(&source.provider_account_id).map(|owner| {
                        let purpose = source.secret.purpose(*owner);
                        (*destination_ref, purpose)
                    }),
                    _ => None,
                }),
        );
        if plan.source_fingerprint.is_some() {
            let scope = lettuce_transfer::LegacyIdScope::new();
            written.extend(
                source
                    .authored_plan()
                    .configuration
                    .audio_providers
                    .iter()
                    .filter_map(|provider| {
                        crate::legacy::legacy_audio_import::legacy_audio_secret(
                            run_id, scope, provider,
                        )
                    }),
            );
        }
        let media_store = LocalMediaBlobStore::new(
            self.authority.managed_files(),
            self.authority
                .read_capability(ManagedRoot::MediaBlobs)
                .map_err(LegacyRestoreError::MediaStore)?,
            self.authority
                .write_capability(ManagedRoot::MediaBlobs)
                .map_err(LegacyRestoreError::MediaStore)?,
            Database::open(database_path).map_err(LegacyRestoreError::Database)?,
            Database::open(database_path).map_err(LegacyRestoreError::Database)?,
        );
        backend
            .legacy_media_importer(&media_store)
            .execute_from_source(source, storage_root, &admission, &plan.media, at)
            .map_err(stage("media"))?;
        self.report_progress(3)?;
        backend
            .legacy_provider_secret_importer(&source.authored_plan().configuration, self.secrets)
            .execute(&admission, at)
            .await
            .map_err(stage("provider secrets"))?;
        self.report_progress(4)?;
        backend
            .legacy_import_executor()
            .execute(&admission, plan, at)
            .map_err(stage("authored graph"))?;
        self.report_progress(5)?;
        backend
            .legacy_asr_importer()
            .execute(&admission, plan, at)
            .map_err(stage("speech learning"))?;
        self.report_progress(6)?;
        backend
            .legacy_provider_model_importer(self.secrets)
            .execute(&admission, plan, at)
            .await
            .map_err(stage("provider models"))?;
        self.report_progress(7)?;
        backend
            .legacy_audio_importer(self.secrets)
            .execute_database_import(&admission, import, at)
            .await
            .map_err(stage("audio"))?;
        self.report_progress(8)?;
        backend
            .legacy_character_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("characters"))?;
        self.report_progress(9)?;
        backend
            .legacy_group_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("groups"))?;
        self.report_progress(10)?;
        crate::legacy::legacy_app_secret_import::store_legacy_app_secrets(
            self.secrets,
            &source.authored_plan().configuration.secrets,
            written,
        )
        .await
        .map_err(stage("app secrets"))?;
        self.report_progress(11)?;
        backend
            .legacy_settings_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("settings"))?;
        self.report_progress(12)?;
        backend
            .legacy_direct_conversation_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("direct conversations"))?;
        self.report_progress(13)?;
        backend
            .legacy_group_conversation_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("group conversations"))?;
        self.report_progress(14)?;
        backend
            .legacy_usage_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("usage records"))?;
        self.report_progress(15)?;
        backend
            .legacy_creation_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("creation helper"))?;
        self.report_progress(16)?;
        backend
            .legacy_image_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("images"))?;
        self.report_progress(17)?;
        backend
            .legacy_llm_metrics_importer()
            .execute_database_import(&admission, import, at)
            .map_err(stage("local generation metrics"))?;
        self.report_progress(18)?;
        let forks = backend
            .database()
            .fork_legacy_message_conflicts(&import.message_conflicts)
            .map_err(stage("message conflicts"))?;
        self.report_progress(19)?;
        if forks.failed > 0 {
            tracing::warn!(
                failed = forks.failed,
                "legacy message conflicts kept only in the import provenance"
            );
        }
        match backend
            .complete_legacy_import(run_id, at)
            .map_err(stage("completion"))?
        {
            LegacyImportRunStatus::Completed => {
                self.report_progress(20)?;
                Ok(())
            }
            _ => Err(LegacyRestoreError::Incomplete),
        }
    }
}

#[cfg(test)]
mod tests {
    use lettuce_platform::DirectorySnapshot;
    use lettuce_settings::InMemorySecretStore;
    use lettuce_transfer::{LegacyBackupInventory, ProviderBackupSource};
    use lettuce_types::ContentHash;

    use super::*;

    #[tokio::test]
    async fn a_legacy_source_with_a_retired_engine_account_restores_the_rest() {
        let root = std::env::temp_dir().join(format!("legacy-restore-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
            .expect("filesystem authority");
        let location = AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
            .expect("database location");
        let secrets = InMemorySecretStore::new();
        let workspace = root.join("legacy-restore-workspace");
        let coordinator =
            LegacyRestoreCoordinator::new(&location, &authority, &workspace, &secrets);
        let engine = lettuce_types::ProviderAccountId::new();
        let kept = lettuce_types::ProviderAccountId::new();
        let kept_model = lettuce_types::ModelProfileId::new();
        let document = |kind, value: serde_json::Value| lettuce_transfer::LegacyBackupDocument {
            kind,
            bytes: zeroize::Zeroizing::new(serde_json::to_vec(&value).expect("document")),
        };
        let compatibility =
            lettuce_transfer::plan_legacy_backup_compatibility(LegacyBackupInventory {
                warnings: Vec::new(),
                version: 1,
                created_at: 1_700_000_000_000,
                app_version: "2.2.5".into(),
                source_hash: ContentHash::parse("ce".repeat(32)).expect("source hash"),
                documents: vec![
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::ProviderCredentials,
                        serde_json::json!([
                            {"id": engine, "provider_id": "lettuce-engine", "label": "Engine", "api_key": "retired", "config": "not-json"},
                            {"id": kept, "provider_id": "openrouter", "label": "Router", "api_key": "kept-secret"}
                        ]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Models,
                        serde_json::json!([
                            {"id": lettuce_types::ModelProfileId::new(), "name": "engine", "display_name": "Engine", "provider_id": "lettuce-engine", "provider_credential_id": engine, "provider_label": "Engine", "created_at": 1},
                            {"id": kept_model, "name": "gpt-4o", "display_name": "GPT-4o", "provider_id": "openrouter", "provider_credential_id": kept, "provider_label": "Router", "created_at": 1}
                        ]),
                    ),
                ],
                media: Vec::new(),
            })
            .expect("compatibility plan");
        let plan = compatibility.legacy_import_plan();
        let receipt = coordinator
            .replace(
                &LegacyDatabaseImportPlan {
                    compatibility,
                    plan,
                    preserved: Vec::new(),
                    message_conflicts: Vec::new(),
                },
                None,
                None,
                TimestampMillis::new(1_700_000_000_100),
            )
            .await
            .expect("a retired engine account does not block the restore");
        let graph = Database::open(&receipt.database_path)
            .expect("restored database")
            .read_provider_backup_graph()
            .expect("restored graph");
        assert_eq!(graph.accounts.len(), 1);
        assert_eq!(graph.accounts[0].provider_kind, "openrouter");
        assert_eq!(graph.accounts[0].label, "Router");
        assert_eq!(graph.profiles.len(), 1);
        assert_eq!(graph.profiles[0].external_model_id, "gpt-4o");
        assert_eq!(graph.profiles[0].provider_account_id, graph.accounts[0].id);
    }

    #[tokio::test]
    async fn a_legacy_source_with_provider_secrets_replaces_the_active_database() {
        let root = std::env::temp_dir().join(format!("legacy-restore-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
            .expect("filesystem authority");
        let location = AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
            .expect("database location");
        let secrets = InMemorySecretStore::new();
        let workspace = root.join("legacy-restore-workspace");
        let coordinator =
            LegacyRestoreCoordinator::new(&location, &authority, &workspace, &secrets);
        let provider_id = lettuce_types::ProviderAccountId::new();
        let credentials = serde_json::json!([{
            "id": provider_id,
            "provider_id": "openrouter",
            "label": "Router",
            "api_key_ref": null,
            "api_key": "provider-secret",
            "base_url": "https://openrouter.ai/api/v1",
            "default_model": null,
            "headers": "{\"X-Client\":\"header-secret\"}",
            "config": null
        }]);
        let compatibility =
            lettuce_transfer::plan_legacy_backup_compatibility(LegacyBackupInventory {
                warnings: Vec::new(),
                version: 2,
                created_at: 1_700_000_000_000,
                app_version: "1.0.0".into(),
                source_hash: ContentHash::parse("cd".repeat(32)).expect("source hash"),
                documents: vec![lettuce_transfer::LegacyBackupDocument {
                    kind: lettuce_transfer::LegacyBackupDocumentKind::ProviderCredentials,
                    bytes: zeroize::Zeroizing::new(
                        serde_json::to_vec(&credentials).expect("credentials document"),
                    ),
                }],
                media: Vec::new(),
            })
            .expect("compatibility plan");
        let plan = compatibility.legacy_import_plan();
        let receipt = coordinator
            .replace(
                &LegacyDatabaseImportPlan {
                    compatibility,
                    plan,
                    preserved: Vec::new(),
                    message_conflicts: Vec::new(),
                },
                None,
                None,
                TimestampMillis::new(1_700_000_000_100),
            )
            .await
            .expect("replace with legacy source");
        let restored = Database::open(&receipt.database_path).expect("restored database");
        let graph = restored
            .read_provider_backup_graph()
            .expect("restored graph");
        assert_eq!(graph.accounts.len(), 1);
        let account = &graph.accounts[0];
        let api_key = secrets
            .load(
                &account.api_key_ref.expect("api key reference"),
                &lettuce_settings::SecretPurpose::ProviderApiKey {
                    owner: account.secret_owner_id,
                },
            )
            .await
            .expect("restored api key");
        assert!(api_key.with(|value| value == "provider-secret"));
        assert_eq!(account.secret_headers.len(), 1);
        assert_eq!(
            lettuce_transfer::backup_sql_text(&graph.legacy_imports.runs[0].run, "status"),
            Some("completed")
        );
    }

    const PNG: [u8; 70] = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 96, 248, 95, 15,
        0, 2, 135, 1, 128, 235, 71, 186, 146, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    fn legacy_message(
        id: &str,
        role: &str,
        parent: Option<&str>,
        content: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "role": role,
            "content": content,
            "created_at": 10,
            "effective_at": 11,
            "visible_in_chat": true,
            "scene_edited": false,
            "prompt_tokens": null,
            "completion_tokens": null,
            "total_tokens": null,
            "first_token_ms": null,
            "tokens_per_second": null,
            "mtp_stats": null,
            "model_id": null,
            "selected_variant_id": null,
            "is_pinned": false,
            "memory_refs": "[]",
            "used_lorebook_entries": "[]",
            "attachments": "[]",
            "reasoning": null,
            "parent_message_id": parent,
            "variants": []
        })
    }

    #[tokio::test]
    async fn a_legacy_source_with_media_characters_and_conversations_replaces_the_database() {
        restore_legacy_media_and_conversations("roleplay").await;
    }

    #[tokio::test]
    async fn companion_legacy_restore_preserves_messages_and_clock_before_epoch() {
        restore_legacy_media_and_conversations("companion").await;
    }

    /// The old app kept a companion's relationship per character and persona; the imported chat carries it in its message log.
    #[tokio::test]
    async fn companion_legacy_restore_hands_the_chat_its_shared_relationship() {
        restore_legacy_source("companion", Some(false), None).await;
    }

    /// A chat with its persona off showed the relationship without a persona, not the one of the persona it names.
    #[tokio::test]
    async fn companion_legacy_restore_reads_a_chat_without_persona_under_the_default_relationship()
    {
        restore_legacy_source("companion", Some(true), None).await;
    }

    /// The memory a companion shared across its chats reaches the imported chat itself, unless sharing was off; either way no pool is left.
    #[tokio::test]
    async fn companion_legacy_restore_hands_the_chat_its_shared_memory_and_leaves_no_pool() {
        for shared in [true, false] {
            restore_legacy_source("companion", None, Some(shared)).await;
        }
    }

    async fn restore_legacy_media_and_conversations(mode: &str) {
        restore_legacy_source(mode, None, None).await;
    }

    /// `shared_relationship` states a stored relationship, and whether the chat has its persona off.
    async fn restore_legacy_source(
        mode: &str,
        shared_relationship: Option<bool>,
        shared_memory: Option<bool>,
    ) {
        let root = std::env::temp_dir().join(format!("legacy-restore-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
            .expect("filesystem authority");
        let location = AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
            .expect("database location");
        let secrets = InMemorySecretStore::new();
        let workspace = root.join("legacy-restore-workspace");
        let coordinator =
            LegacyRestoreCoordinator::new(&location, &authority, &workspace, &secrets);
        let persona = uuid::Uuid::from_u128(1).to_string();
        let character = uuid::Uuid::from_u128(2).to_string();
        let session = uuid::Uuid::from_u128(3).to_string();
        let first_message = uuid::Uuid::from_u128(4).to_string();
        let second_message = uuid::Uuid::from_u128(5).to_string();
        let attachment = uuid::Uuid::from_u128(6).to_string();
        let document = |kind, value: serde_json::Value| lettuce_transfer::LegacyBackupDocument {
            kind,
            bytes: zeroize::Zeroizing::new(serde_json::to_vec(&value).expect("document")),
        };
        let media = |root, segments: &[&str]| {
            lettuce_transfer::LegacyBackupMedia::from_bytes(
                root,
                segments
                    .iter()
                    .map(|segment| (*segment).to_owned())
                    .collect(),
                zeroize::Zeroizing::new(PNG.to_vec()),
            )
        };
        let mut reply = legacy_message(
            &second_message,
            "assistant",
            Some(&first_message),
            "Hello there",
        );
        reply["effective_at"] = serde_json::json!(-315_619_199_000_i64);
        reply["attachments"] = serde_json::json!([{
            "id": attachment,
            "data": "",
            "mimeType": "image/png",
            "filename": "a lighthouse at dusk",
            "storagePath": format!("sessions/{character}/{session}/ai_{second_message}_{attachment}.webp")
        }])
        .to_string()
        .into();
        let playground_image = uuid::Uuid::from_u128(7).to_string();
        let playground = serde_json::json!([{
            "id": "playground-1",
            "created_at": 30,
            "provider_id": "sdcpp",
            "model_id": "missing-model",
            "model_name": "Flux",
            "prompt": "a lighthouse",
            "negative_prompt": null,
            "seed": 42,
            "params_json": "{\"size\":\"512x512\"}",
            "status": "complete",
            "error": null,
            "images_json": serde_json::json!([
                {"assetId": playground_image, "filePath": "/old/images/x.png", "mimeType": "image/png", "width": 1, "height": 1},
                {"assetId": "gone-image", "filePath": "/old/images/gone.png", "mimeType": "image/png"}
            ])
            .to_string()
        }]);
        let background = format!(
            "data:image/png;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG)
        );
        let mut greeting = legacy_message(&first_message, "user", None, "Hello Mira");
        greeting["effective_at"] = serde_json::json!(-315_619_200_000_i64);
        greeting["attachments"] = reply["attachments"].clone();
        let compatibility = {
            let mut inventory = LegacyBackupInventory {
                warnings: Vec::new(),
                version: 1,
                created_at: 1,
                app_version: "legacy".into(),
                source_hash: ContentHash::parse("ef".repeat(32)).expect("source hash"),
                documents: vec![
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::PlaygroundGenerations,
                        playground,
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Personas,
                        serde_json::json!([{
                            "id": persona,
                            "title": "User",
                            "description": "User profile",
                            "avatar_path": "persona.png",
                            "created_at": 1,
                            "updated_at": 1
                        }]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Characters,
                        serde_json::json!([{
                            "id": character,
                            "name": "Mira",
                            "mode": mode,
                            "companion": shared_memory.map(|shared| {
                                serde_json::json!({"memory": {"sharedAcrossSessions": shared}}).to_string()
                            }),
                            "avatar_path": "mira.png",
                            "created_at": 1,
                            "updated_at": 1
                        }]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Sessions,
                        serde_json::json!([{
                            "id": session,
                            "character_id": character,
                            "title": "Conversation",
                            "parent_session_id": null,
                            "branched_from_message_id": null,
                            "root_session_id": session,
                            "background_image_path": background,
                            "system_prompt": null,
                            "mode": mode,
                            "selected_scene_id": null,
                            "author_note": null,
                            "persona_id": persona,
                            "persona_disabled": shared_relationship == Some(true),
                            "voice_autoplay": false,
                            "prompt_template_id": null,
                            "lorebook_ids_override": "[]",
                            "temperature": null,
                            "top_p": null,
                            "max_output_tokens": null,
                            "frequency_penalty": null,
                            "presence_penalty": null,
                            "top_k": null,
                            "advanced_model_settings": "{\"temperature\":0.55,\"llamaThreads\":8}",
                            "companion_state": "{\"preferences\":{\"timeAwarenessEnabled\":true,\"timeOverride\":{\"mode\":\"frozen\",\"anchorMs\":-315619200000,\"setAtMs\":1}}}",
                            "memories": "[]",
                            "memory_embeddings": "[]",
                            "memory_summary": "They met at the lighthouse.",
                            "memory_summary_token_count": 0,
                            "memory_tool_events": serde_json::json!([
                                {"status": "success", "windowMessageIds": [first_message]},
                                {"status": "error", "windowMessageIds": [second_message]},
                                {"revertedAt": 5, "windowMessageIds": [second_message]}
                            ])
                            .to_string(),
                            "memory_status": null,
                            "memory_error": null,
                            "memory_progress_step": 0,
                            "archived": false,
                            "created_at": 1,
                            "updated_at": 20,
                            "messages": [
                                greeting,
                                reply
                            ]
                        }]),
                    ),
                ],
                media: vec![
                    media(
                        lettuce_transfer::LegacyBackupMediaRoot::Avatars,
                        &[&format!("persona-{persona}"), "persona.png"],
                    ),
                    media(
                        lettuce_transfer::LegacyBackupMediaRoot::Avatars,
                        &[&format!("character-{character}"), "mira.png"],
                    ),
                    media(
                        lettuce_transfer::LegacyBackupMediaRoot::Images,
                        &[&format!("{playground_image}.png")],
                    ),
                    media(
                        lettuce_transfer::LegacyBackupMediaRoot::Sessions,
                        &[
                            character.as_str(),
                            session.as_str(),
                            &format!("ai_{second_message}_{attachment}.webp"),
                        ],
                    ),
                ],
            };
            if mode == "companion" {
                inventory.documents.push(document(
                    lettuce_transfer::LegacyBackupDocumentKind::CompanionSharedMemory,
                    serde_json::json!([{
                        "character_id": character,
                        "memories": if shared_memory.is_some() { r#"["Mira keeps the lighthouse"]"# } else { "[]" },
                        "memory_summary_token_count": 0,
                        "memory_tool_events": "[]",
                        "soul_growth": "[]",
                        "relationship_states": if let Some(persona_off) = shared_relationship {
                            let relationship = |closeness: f64| serde_json::json!({
                                "closeness": closeness, "trust": 0.5, "affection": 0.3, "tension": 0.1,
                                "stability": 0.8, "interactionCount": 7, "lastInteractionAt": 20
                            });
                            let (shown, other) = if persona_off {
                                ("__default__", persona.as_str())
                            } else {
                                (persona.as_str(), "__default__")
                            };
                            serde_json::json!({ shown: relationship(0.4), other: relationship(-0.4) })
                                .to_string()
                        } else {
                            "{}".to_owned()
                        },
                        "episodes": [{
                            "session_id": session,
                            "persona_key": persona,
                            "started_at": 1,
                            "ended_at": 20,
                            "updated_at": 10
                        }],
                        "created_at": 1,
                        "updated_at": 20
                    }]),
                ));
            }
            lettuce_transfer::plan_legacy_backup_compatibility(inventory)
                .expect("compatibility plan")
        };
        let plan = compatibility.legacy_import_plan();
        assert_eq!(plan.media.media.len(), 5);
        let receipt = coordinator
            .replace(
                &LegacyDatabaseImportPlan {
                    compatibility,
                    plan,
                    preserved: Vec::new(),
                    message_conflicts: Vec::new(),
                },
                None,
                None,
                TimestampMillis::new(1_700_000_000_100),
            )
            .await
            .expect("replace with legacy source");
        assert_eq!(
            location.active_path().expect("active database"),
            receipt.database_path
        );
        let restored = Database::open(&receipt.database_path).expect("restored database");
        let graph = restored
            .read_provider_backup_graph()
            .expect("restored graph");
        assert_eq!(graph.authored.personas.len(), 1);
        assert_eq!(graph.authored.characters.len(), 1);
        assert_eq!(
            graph.companion_state.sessions.len(),
            usize::from(mode == "companion")
        );
        if mode == "companion" {
            let episode = &graph.companion_state.episodes[0];
            assert_eq!(episode.started_at, TimestampMillis::new(1));
            assert_eq!(episode.ended_at, Some(TimestampMillis::new(20)));
            assert_eq!(episode.updated_at, TimestampMillis::new(20));
        }
        if shared_relationship.is_some() {
            assert!(graph.companion_state.relationships.is_empty());
            let owner = graph.companion_state.sessions[0].owner;
            let relationship = lettuce_companions::CompanionStateRepository::get(&restored, owner)
                .expect("read companion state")
                .expect("companion state")
                .state
                .relationship_state;
            assert_eq!(
                relationship,
                lettuce_companions::RelationshipState {
                    closeness: 0.4,
                    trust: 0.5,
                    affection: 0.3,
                    tension: 0.1,
                    stability: 0.8,
                    interaction_count: 7,
                    last_interaction_at: TimestampMillis::new(20),
                }
            );
        }
        let connection = rusqlite::Connection::open(&receipt.database_path).expect("raw database");
        for sql in [
            "SELECT count(*) FROM conversation_memory_spaces WHERE pooled <> 0",
            "SELECT count(*) FROM sqlite_master WHERE name LIKE '%companion_memory_pools%' OR name LIKE 'staged_%'",
            "SELECT count(*) FROM companion_soul_states WHERE scope = ''",
            "SELECT count(*) FROM companion_soul_facts WHERE scope = ''",
            "SELECT count(*) FROM characters WHERE defaults_json LIKE '%AcrossChats%'",
            "SELECT count(*) FROM pragma_foreign_key_check",
        ] {
            let left: i64 = connection.query_row(sql, [], |row| row.get(0)).expect(sql);
            assert_eq!(left, 0, "{sql}");
        }
        let declared =
            |connection: &rusqlite::Connection| -> Vec<(String, String, Option<String>)> {
                connection
                    .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
                    .expect("schema")
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .expect("rows")
                    .collect::<Result<_, _>>()
                    .expect("schema")
            };
        let fresh = root.join("fresh.sqlite3");
        drop(Database::open(&fresh).expect("fresh database"));
        assert_eq!(
            declared(&connection),
            declared(&rusqlite::Connection::open(&fresh).expect("raw database"))
        );
        drop(connection);
        if let Some(shared) = shared_memory {
            let memories = graph
                .memory
                .spaces
                .iter()
                .flat_map(|space| &space.snapshot.items)
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                memories,
                if shared {
                    vec!["Mira keeps the lighthouse"]
                } else {
                    Vec::new()
                }
            );
        }
        assert_eq!(graph.authored.media_assets.len(), 5);
        let playground = &graph.playground_history;
        assert_eq!(playground.entries.len(), 1);
        assert_eq!(
            lettuce_transfer::backup_sql_text(&playground.entries[0], "origin"),
            Some("imported")
        );
        assert_eq!(
            lettuce_transfer::backup_sql_text(&playground.entries[0], "params_json"),
            Some("{\"size\":\"512x512\"}")
        );
        assert_eq!(playground.images.len(), 2);
        let generated = lettuce_transfer::backup_sql_text(&playground.images[0], "asset_id")
            .expect("imported playground image")
            .parse::<lettuce_types::AssetId>()
            .expect("asset id");
        assert_eq!(
            lettuce_media::MediaAssetRepository::get(&restored, generated)
                .expect("read asset")
                .expect("playground asset")
                .kind,
            lettuce_media::AssetKind::GeneratedImage
        );
        assert_eq!(
            playground.images[1].get("asset_id"),
            Some(&lettuce_transfer::BackupSqlValue::Null)
        );
        assert_eq!(
            lettuce_transfer::backup_sql_text(&playground.images[1], "source_asset_id"),
            Some("gone-image")
        );
        let reply = graph.conversation_history.conversations[0]
            .messages
            .iter()
            .find(|message| message.message.role == lettuce_conversations::MessageRole::Assistant)
            .expect("assistant reply");
        assert_eq!(
            reply.message.effective_time,
            TimestampMillis::new(-315_619_199_000)
        );
        let attached = reply.candidates[0]
            .parts
            .iter()
            .find_map(|part| match part {
                lettuce_conversations::MessagePart::MediaAsset { asset_id, role } => {
                    Some((*asset_id, *role))
                }
                _ => None,
            })
            .expect("legacy attachment part");
        assert_eq!(
            attached.1,
            lettuce_conversations::MediaAssetRole::Attachment
        );
        let greeting = graph.conversation_history.conversations[0]
            .messages
            .iter()
            .find(|message| message.message.role == lettuce_conversations::MessageRole::User)
            .expect("user greeting");
        assert_eq!(
            greeting.message.effective_time,
            TimestampMillis::new(-315_619_200_000)
        );
        assert!(greeting.revisions[0].parts.contains(
            &lettuce_conversations::MessagePart::MediaAsset {
                asset_id: attached.0,
                role: lettuce_conversations::MediaAssetRole::Attachment,
            }
        ));
        let asset = lettuce_media::MediaAssetRepository::get(&restored, attached.0)
            .expect("read asset")
            .expect("attachment asset");
        assert_eq!(asset.kind, lettuce_media::AssetKind::MessageImage);
        assert_eq!(
            asset.provenance.source_label.as_deref(),
            Some("a lighthouse at dusk")
        );
        assert_eq!(graph.conversation_history.conversations.len(), 1);
        assert_eq!(
            graph.conversation_history.conversations[0].messages.len(),
            2
        );
        let settings = graph.conversation_history.conversations[0]
            .aggregate
            .conversation
            .current_settings
            .as_ref()
            .expect("conversation settings");
        assert_eq!(
            settings.model_settings.chat_parameters.temperature,
            Some(0.55)
        );
        assert_eq!(settings.model_settings.llama_cpp.threads, Some(8));
        assert_eq!(
            settings.companion_clock,
            (mode == "companion").then_some(lettuce_conversations::ConversationClockSettings {
                time_awareness_enabled: true,
                time_override: lettuce_conversations::ConversationTimeOverride::Frozen {
                    anchor_at: TimestampMillis::new(-315_619_200_000),
                },
            }),
            "legacy honoured a session clock only in companion mode"
        );
        let Some(lettuce_conversations::ConversationBackground::Image { asset_id }) =
            settings.background
        else {
            panic!("imported conversation background");
        };
        assert_eq!(
            lettuce_media::MediaAssetRepository::get(&restored, asset_id)
                .expect("read asset")
                .expect("background asset")
                .kind,
            lettuce_media::AssetKind::OtherImage
        );
        let summary = graph.memory.spaces[0]
            .summary
            .as_ref()
            .expect("imported memory summary");
        assert_eq!((summary.window_start, summary.window_end), (0, 1));
        let mut exported = graph.clone();
        lettuce_transfer::canonicalize_and_validate(&mut exported)
            .expect("a legacy-restored database backs up again");
        assert_eq!(
            lettuce_transfer::backup_sql_text(&graph.legacy_imports.runs[0].run, "status"),
            Some("completed")
        );
    }

    fn legacy_row_hex(message_id: &str, content: &str) -> String {
        let mut bytes = Vec::new();
        let text = |bytes: &mut Vec<u8>, value: &str| {
            bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        };
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        text(&mut bytes, "id");
        text(&mut bytes, "content");
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        bytes.extend_from_slice(&3_u32.to_le_bytes());
        text(&mut bytes, message_id);
        bytes.push(1);
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        for value in [message_id, content] {
            bytes.extend_from_slice(&3_u32.to_le_bytes());
            text(&mut bytes, value);
        }
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[tokio::test]
    async fn legacy_metrics_follow_their_direct_and_group_messages_and_survive_a_second_restore() {
        legacy_history_restore(0).await;
    }

    #[tokio::test]
    async fn legacy_history_keeps_short_memory_ids_and_a_deleted_group_member() {
        legacy_history_restore(1).await;
    }

    #[tokio::test]
    async fn legacy_history_keeps_a_group_with_no_surviving_members() {
        legacy_history_restore(2).await;
    }

    #[tokio::test]
    async fn legacy_history_keeps_an_archived_group_with_only_muted_members() {
        legacy_history_restore(3).await;
    }

    async fn legacy_history_restore(historical_shape: u8) {
        let deleted_member = historical_shape != 0;
        let root = std::env::temp_dir().join(format!("legacy-restore-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
            .expect("filesystem authority");
        let location = AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
            .expect("database location");
        let secrets = InMemorySecretStore::new();
        let workspace = root.join("legacy-restore-workspace");
        let coordinator =
            LegacyRestoreCoordinator::new(&location, &authority, &workspace, &secrets);
        let id = |value: u128| uuid::Uuid::from_u128(value).to_string();
        let (provider, model, ada, grace, session, group, group_session) =
            (id(1), id(2), id(3), id(4), id(5), id(6), id(7));
        let (greeting, reply, group_greeting, group_reply) = (id(10), id(11), id(12), id(13));
        let document = |kind, value: serde_json::Value| lettuce_transfer::LegacyBackupDocument {
            kind,
            bytes: zeroize::Zeroizing::new(serde_json::to_vec(&value).expect("document")),
        };
        let variant = |variant: &str, created_at: i64| {
            serde_json::json!({
                "id": variant,
                "content": format!("take {variant}"),
                "speaker_character_id": if deleted_member { &grace } else { &ada },
                "created_at": created_at,
                "attachments": "[]"
            })
        };
        let mut direct_reply =
            legacy_message(&reply, "assistant", Some(&greeting), "take variant-a");
        direct_reply["variants"] =
            serde_json::json!([variant("variant-a", 12), variant("variant-b", 13)]);
        direct_reply["selected_variant_id"] = "variant-a".into();
        let group_message = |message: &str, role: &str, parent: Option<&str>, variants| {
            serde_json::json!({
                "id": message,
                "role": role,
                "content": "hello",
                "speaker_character_id": (role == "assistant").then_some(if deleted_member { &grace } else { &ada }),
                "turn_number": 1,
                "created_at": 20,
                "selected_variant_id": (role == "assistant").then_some("group-variant"),
                "is_pinned": false,
                "attachments": "[]",
                "used_lorebook_entries": "[]",
                "memory_refs": "[]",
                "parent_message_id": parent,
                "variants": variants
            })
        };
        let members = if historical_shape == 2 {
            serde_json::to_string(&[grace.clone(), id(8)]).expect("deleted members")
        } else {
            serde_json::to_string(&[&ada, &grace]).expect("members")
        };
        let metric = |metric: &str, created_at: i64, message: Option<&str>| {
            serde_json::json!({
                "id": metric,
                "created_at": created_at,
                "model_name": "/models/local.gguf",
                "summary_json": format!("{{\"completionTokens\":{created_at}}}"),
                "samples_json": "[]",
                "message_id": message
            })
        };
        let embeddings = if deleted_member {
            serde_json::json!([{
                "id": "123456", "text": "A retained legacy memory",
                "embedding": vec![0.125_f32; 64],
                "embeddingDimensions": 64, "embeddingSourceVersion": "v4",
                "createdAt": 1, "lastAccessedAt": 20,
                "category": "plot_event"
            }])
            .to_string()
        } else {
            "[]".to_owned()
        };
        let source = |title: &str| {
            lettuce_transfer::plan_legacy_backup_compatibility(LegacyBackupInventory {
                warnings: Vec::new(),
                version: 1,
                created_at: 1,
                app_version: "legacy".into(),
                source_hash: ContentHash::parse("ef".repeat(32)).expect("source hash"),
                documents: vec![
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::ProviderCredentials,
                        serde_json::json!([{
                            "id": provider,
                            "provider_id": "openrouter",
                            "label": "Router",
                            "api_key_ref": null,
                            "api_key": "provider-secret",
                            "base_url": "https://openrouter.ai/api/v1",
                            "default_model": null,
                            "headers": null,
                            "config": null
                        }]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Models,
                        serde_json::json!([{
                            "id": model,
                            "name": "gpt-4o",
                            "provider_id": "openrouter",
                            "provider_credential_id": provider,
                            "provider_label": "Router",
                            "display_name": "GPT-4o",
                            "created_at": 1,
                            "model_type": "chat",
                            "input_scopes": "[\"text\"]",
                            "output_scopes": "[\"text\"]"
                        }]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Settings,
                        serde_json::json!({
                            "default_provider_credential_id": provider,
                            "default_model_id": model,
                            "app_state": {},
                            "advanced_model_settings": null,
                            "prompt_template_id": null,
                            "system_prompt": null,
                            "migration_version": 92,
                            "advanced_settings": null,
                            "created_at": 1,
                            "updated_at": 1
                        }),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Characters,
                        if deleted_member {
                            serde_json::json!([
                                {"id": ada, "name": "Ada", "created_at": 1, "updated_at": 1}
                            ])
                        } else {
                            serde_json::json!([
                                {"id": ada, "name": "Ada", "created_at": 1, "updated_at": 1},
                                {"id": grace, "name": "Grace", "created_at": 1, "updated_at": 1}
                            ])
                        },
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::Sessions,
                        serde_json::json!([{
                            "id": session,
                            "character_id": ada,
                            "title": title,
                            "mode": "roleplay",
                            "persona_disabled": false,
                            "lorebook_ids_override": "[]",
                            "memories": "[]",
                            "memory_embeddings": embeddings,
                            "memory_summary_token_count": 0,
                            "memory_tool_events": "[]",
                            "archived": false,
                            "created_at": 1,
                            "updated_at": 20,
                            "messages": [
                                legacy_message(&greeting, "user", None, "Hello Ada"),
                                direct_reply.clone()
                            ]
                        }]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::MemoryEmbeddings,
                        if deleted_member { serde_json::json!([{
                            "session_id": session,
                            "session_kind": "session",
                            "memory_embeddings": embeddings
                        }]) } else { serde_json::json!([]) },
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::GroupCharacters,
                        serde_json::json!([{
                            "id": group,
                            "name": "Room",
                            "character_ids": members,
                            "muted_character_ids": if historical_shape == 3 { serde_json::json!([ada]).to_string() } else { "[]".to_owned() },
                            "created_at": 1,
                            "updated_at": 1,
                            "archived": historical_shape == 3,
                            "chat_type": "conversation",
                            "lorebook_ids": "[]",
                            "disable_character_lorebooks": false,
                            "speaker_selection_method": "llm",
                            "memory_type": "manual"
                        }]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::GroupSessions,
                        serde_json::json!([{
                            "id": group_session,
                            "group_character_id": group,
                            "name": "Room chat",
                            "character_ids": members,
                            "muted_character_ids": "[]",
                            "created_at": 1,
                            "updated_at": 1,
                            "archived": false,
                            "chat_type": "conversation",
                            "lorebook_ids": "[]",
                            "disable_character_lorebooks": false,
                            "memories": "[]",
                            "memory_embeddings": "[]",
                            "memory_summary": "",
                            "memory_summary_token_count": 0,
                            "memory_tool_events": "[]",
                            "speaker_selection_method": "llm",
                            "memory_type": "manual",
                            "config_overrides": "{\"version\":1}",
                            "character_model_overrides": "{}",
                            "participation": [],
                            "messages": [
                                group_message(&group_greeting, "user", None, serde_json::json!([])),
                                group_message(
                                    &group_reply,
                                    "assistant",
                                    Some(&group_greeting),
                                    serde_json::json!([variant("group-variant", 21)])
                                )
                            ]
                        }]),
                    ),
                    document(
                        lettuce_transfer::LegacyBackupDocumentKind::LlmGenerationMetrics,
                        serde_json::json!([
                            metric("reply-old", 30, Some(&reply)),
                            metric("reply-new", 31, Some(&reply)),
                            metric("group-reply", 32, Some(&group_reply)),
                            metric("greeting", 33, Some(&greeting)),
                            metric("gone", 34, Some("deleted-message")),
                            metric("free", 35, None)
                        ]),
                    ),
                ],
                media: Vec::new(),
            })
            .expect("compatibility plan")
        };
        let import_of = |title: &str| {
            let compatibility = source(title);
            assert_eq!(compatibility.llm_metrics.metrics.len(), 6);
            let plan = compatibility.legacy_import_plan();
            let scope = lettuce_transfer::LegacyIdScope::new();
            let preserved = vec![
                lettuce_transfer::LegacyPreservedRow {
                    source_table: "companion_turn_effects".into(),
                    source_key: "effect-1".into(),
                    row_json: serde_json::json!({
                        "id": "effect-1",
                        "session_id": session,
                        "user_message_id": greeting,
                        "assistant_message_id": reply,
                        "created_at": 40,
                        "updated_at": 41,
                        "status": "ready",
                        "summary": "Trust +0.10",
                        "relationship_delta": serde_json::json!({
                            "closeness": 0.0, "trust": 0.1, "affection": 0.0,
                            "tension": 0.0, "stability": 0.0
                        }).to_string(),
                        "emotion_delta": serde_json::json!({
                            "felt": {}, "expressed": {}, "blocked": {}
                        }).to_string(),
                        "signal_changes": "{\"added\":[\"curious\"],\"removed\":[]}",
                        "memory_changes": "{\"added\":[],\"updated\":[],\"superseded\":[]}",
                        "source_window": serde_json::json!({
                            // Assistant-first: legacy serialised these ids from a
                            // `HashSet`, so the order was unstable. The import must
                            // still verify against the canonical [user, assistant].
                            "messageIds": [reply, greeting],
                            // One millisecond before the effect's created_at (40):
                            // legacy read the job's enqueue time just before the
                            // effect row. The import must clamp it up to 40.
                            "enqueuedAt": 39
                        }).to_string()
                    })
                    .to_string(),
                },
                lettuce_transfer::LegacyPreservedRow {
                    source_table: "sync_v2_conflicts".into(),
                    source_key: "conflict-0".into(),
                    row_json: serde_json::json!({
                        "conflict_id": "conflict-0",
                        "table_name": "messages",
                        "local_row": {"hex": legacy_row_hex(&reply, "Edited on the other device")},
                        "incoming_row": {"hex": legacy_row_hex(&reply, "Edited here")},
                        "status": "unresolved",
                        "detected_at": 50
                    })
                    .to_string(),
                },
                lettuce_transfer::LegacyPreservedRow {
                    source_table: "sync_v2_conflicts".into(),
                    source_key: "conflict-00".into(),
                    row_json: serde_json::json!({
                        "conflict_id": "conflict-00",
                        "table_name": "messages",
                        "local_row": {"hex": legacy_row_hex(&reply, "Settled long ago")},
                        "status": "resolved",
                        "detected_at": 51
                    })
                    .to_string(),
                },
                lettuce_transfer::LegacyPreservedRow {
                    source_table: "sync_v2_conflicts".into(),
                    source_key: "conflict-01".into(),
                    row_json: serde_json::json!({
                        "conflict_id": "conflict-01",
                        "table_name": "messages",
                        "local_row": {"hex": legacy_row_hex(&greeting, "A different opening")},
                        "status": "unresolved",
                        "detected_at": 52
                    })
                    .to_string(),
                },
                lettuce_transfer::LegacyPreservedRow {
                    source_table: "sync_v2_conflicts".into(),
                    source_key: "conflict-1".into(),
                    row_json: serde_json::json!({
                        "conflict_id": "conflict-1",
                        "table_name": "characters",
                        "local_row": {"hex": "7b7d"},
                        "status": "unresolved"
                    })
                    .to_string(),
                },
            ];
            let mut plan = plan;
            let (message_conflicts, skipped) =
                lettuce_transfer::legacy_message_conflicts(&compatibility, &preserved, scope);
            plan.later_skips.extend(skipped);
            plan.later_skips.sort();
            (
                LegacyDatabaseImportPlan {
                    compatibility,
                    plan,
                    preserved,
                    message_conflicts,
                },
                scope,
            )
        };
        let (import, scope) = import_of("Conversation");
        let (changed, changed_scope) = import_of("Renamed conversation");
        assert_ne!(
            import.plan.source_fingerprint,
            changed.plan.source_fingerprint
        );
        assert_eq!(scope, changed_scope);
        let check =
            |database: &Database, scope: lettuce_transfer::LegacyIdScope| {
                let graph = database
                    .read_provider_backup_graph()
                    .expect("restored graph");
                if deleted_member {
                    let memory_id = lettuce_types::MemoryId::from_uuid(scope.derived(
                        "memory",
                        &session,
                        "memory-item:123456",
                    ));
                    assert!(graph.memory.spaces.iter().any(|space| {
                        space.snapshot.items.iter().any(|item| {
                            item.id == memory_id && item.text == "A retained legacy memory"
                        })
                    }));
                    assert!(
                        graph
                            .memory_projections
                            .projections
                            .iter()
                            .any(|projection| { projection.memory_id == memory_id })
                    );
                    let restored_group = graph
                        .conversation_history
                        .conversations
                        .iter()
                        .find(|value| {
                            value.aggregate.conversation.id
                                == lettuce_types::ConversationId::from_uuid(
                                    scope.source("conversation", &group_session),
                                )
                        })
                        .expect("history of the undersized group");
                    assert_eq!(restored_group.messages.len(), 2);
                    let deleted = restored_group
                        .aggregate
                        .conversation
                        .participants
                        .iter()
                        .find(|participant| participant.display_name == "Unknown")
                        .expect("deleted speaker retained");
                    assert!(!deleted.enabled);
                    assert!(deleted.muted);
                    let reply_id =
                        lettuce_types::MessageId::from_uuid(scope.source("message", &group_reply));
                    let reply = restored_group
                        .messages
                        .iter()
                        .find(|value| value.message.id == reply_id)
                        .expect("deleted speaker reply");
                    assert_eq!(reply.message.author_participant_id, Some(deleted.id));
                    assert_eq!(reply.candidates.len(), 1);
                }
                let found = |legacy: &str| {
                    let message_id =
                        lettuce_types::MessageId::from_uuid(scope.source("message", legacy));
                    let conversation = graph
                        .conversation_history
                        .conversations
                        .iter()
                        .find(|conversation| {
                            conversation
                                .messages
                                .iter()
                                .any(|message| message.message.id == message_id)
                        })
                        .expect("imported message");
                    let message = conversation
                        .messages
                        .iter()
                        .find(|message| message.message.id == message_id)
                        .expect("imported message");
                    let attempt = match message.message.active_render_source {
                        lettuce_conversations::MessageRenderSource::Candidate(active) => message
                            .candidates
                            .iter()
                            .find(|candidate| candidate.id == active)
                            .map(|candidate| candidate.attempt_id.to_string()),
                        lettuce_conversations::MessageRenderSource::Revision(_) => None,
                    };
                    let metric = database
                        .llm_generation_metric_for_message(
                            &conversation.aggregate.conversation.id.to_string(),
                            &message_id.to_string(),
                        )
                        .expect("metric by message");
                    if let Some(metric) = &metric {
                        assert_eq!(Some(&metric.id), attempt.as_ref());
                    }
                    metric
                };
                let reply_metric = found(&reply).expect("the reply's metric");
                assert_eq!(reply_metric.created_at, 31);
                assert_eq!(
                    reply_metric.summary,
                    serde_json::json!({"completionTokens": 31})
                );
                assert_eq!(
                    reply_metric.id,
                    lettuce_types::GenerationAttemptId::from_uuid(scope.derived(
                        "generation_attempt",
                        "variant-a",
                        "attempt"
                    ))
                    .to_string()
                );
                let group_metric = found(&group_reply).expect("the group reply's metric");
                assert_eq!(group_metric.created_at, 32);
                assert_ne!(group_metric.id, "group-reply");
                assert_eq!(found(&greeting), None);
                let mut ids = database
                    .llm_generation_metrics(None)
                    .expect("metrics")
                    .into_iter()
                    .map(|metric| metric.id)
                    .collect::<Vec<_>>();
                ids.sort();
                let mut expected = vec![
                    "free".to_owned(),
                    "gone".to_owned(),
                    "greeting".to_owned(),
                    "reply-old".to_owned(),
                    reply_metric.id,
                    group_metric.id,
                ];
                expected.sort();
                assert_eq!(ids, expected);
            };
        let first = coordinator
            .replace(&import, None, None, TimestampMillis::new(1_700_000_000_100))
            .await
            .expect("replace with legacy source");
        let restored = Database::open(&first.database_path).expect("restored database");
        check(&restored, scope);
        let graph = restored
            .read_provider_backup_graph()
            .expect("restored graph");
        let preserved = &graph.legacy_imports.runs[0].preserved_rows;
        assert_eq!(preserved.len(), 5);
        assert!(graph.legacy_imports.runs[0].skips.iter().any(|skip| {
            lettuce_transfer::backup_sql_text(skip, "source_key") == Some("conflict-01")
                && lettuce_transfer::backup_sql_text(skip, "reason") == Some("no_fork_point")
        }));
        let reply_id = lettuce_types::MessageId::from_uuid(scope.source("message", &reply));
        let forked = graph
            .conversation_history
            .conversations
            .iter()
            .find(|conversation| {
                conversation
                    .messages
                    .iter()
                    .any(|message| message.message.id == reply_id)
            })
            .expect("reply conversation");
        let mut forked_texts = forked
            .aggregate
            .branches
            .iter()
            .filter(|branch| branch.parent_branch_id.is_some())
            .flat_map(|fork| {
                forked
                    .messages
                    .iter()
                    .filter(move |message| message.message.branch_id == fork.id)
            })
            .flat_map(|message| message.revisions[0].parts.clone())
            .collect::<Vec<_>>();
        forked_texts.sort_by_key(|part| format!("{part:?}"));
        assert_eq!(
            forked_texts,
            vec![
                lettuce_conversations::MessagePart::Text {
                    text: "Edited here".into()
                },
                lettuce_conversations::MessagePart::Text {
                    text: "Edited on the other device".into()
                },
            ]
        );
        let forks =
            lettuce_sync::ConversationForkRepository::unresolved_conversation_forks(&restored)
                .expect("fork notices");
        assert_eq!(forks.len(), 2);
        // The legacy turn effect lands in the log rows of its turn; its memory status is not carried.
        assert!(graph.companion_effects.effects.is_empty());
        let reply_id = lettuce_types::MessageId::from_uuid(scope.source("message", &reply));
        let rows = &graph.companion_effects.message_effects;
        let conversation_id = rows
            .iter()
            .find(|row| row.message_id == reply_id)
            .expect("the reply's log row")
            .conversation_id;
        let effect = rows
            .iter()
            .find(|row| {
                row.conversation_id == conversation_id && row.draft.relationship_delta.trust == 0.1
            })
            .expect("the turn's delta is in the log");
        assert_eq!(
            effect.draft.signal_changes.added,
            vec!["curious".to_owned()]
        );
        let backend = AppBackend::open(
            &first.database_path,
            TimestampMillis::new(1_700_000_000_200),
        )
        .expect("reopen backend");
        let admission = backend
            .legacy_import_admission()
            .admit(
                first.run_id,
                &import.compatibility.database_inventory(),
                &import.plan,
                TimestampMillis::new(1_700_000_000_200),
            )
            .expect("replayed admission");
        assert!(
            backend
                .legacy_llm_metrics_importer()
                .execute_database_import(
                    &admission,
                    &import,
                    TimestampMillis::new(1_700_000_000_200)
                )
                .expect("replayed metrics")
                .replayed
        );
        drop(backend);
        check(&restored, scope);
        drop(restored);
        let second = coordinator
            .replace(&import, None, None, TimestampMillis::new(1_700_000_000_300))
            .await
            .expect("second replace carries the first database's metrics");
        assert_eq!(second.previous_database_path, first.database_path);
        check(
            &Database::open(&second.database_path).expect("second database"),
            scope,
        );
        let third = coordinator
            .replace(
                &changed,
                None,
                None,
                TimestampMillis::new(1_700_000_000_400),
            )
            .await
            .expect("a changed source replaces the second database");
        assert_eq!(third.previous_database_path, second.database_path);
        check(
            &Database::open(&third.database_path).expect("third database"),
            changed_scope,
        );
    }

    #[tokio::test]
    async fn an_empty_legacy_source_replaces_the_active_database_with_a_completed_run() {
        let root = std::env::temp_dir().join(format!("legacy-restore-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
            .expect("filesystem authority");
        let location = AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
            .expect("database location");
        let secrets = InMemorySecretStore::new();
        let workspace = root.join("legacy-restore-workspace");
        let measured = std::sync::Mutex::new(Vec::new());
        let progress = |completed, total| {
            measured.lock().expect("progress").push((completed, total));
            Ok(())
        };
        let coordinator =
            LegacyRestoreCoordinator::new(&location, &authority, &workspace, &secrets)
                .with_progress(&progress);
        let compatibility =
            lettuce_transfer::plan_legacy_backup_compatibility(LegacyBackupInventory {
                warnings: Vec::new(),
                version: 2,
                created_at: 1_700_000_000_000,
                app_version: "1.0.0".into(),
                source_hash: ContentHash::parse("ab".repeat(32)).expect("source hash"),
                documents: Vec::new(),
                media: Vec::new(),
            })
            .expect("compatibility plan");
        let plan = compatibility.legacy_import_plan();
        let receipt = coordinator
            .replace(
                &LegacyDatabaseImportPlan {
                    compatibility,
                    plan,
                    preserved: Vec::new(),
                    message_conflicts: Vec::new(),
                },
                None,
                None,
                TimestampMillis::new(1_700_000_000_100),
            )
            .await
            .expect("replace with legacy source");
        assert_eq!(
            location.active_path().expect("active database"),
            receipt.database_path
        );
        assert_eq!(
            *measured.lock().expect("progress"),
            (1..=20)
                .map(|completed| (completed, 20))
                .collect::<Vec<_>>()
        );
        let restored = Database::open(&receipt.database_path).expect("restored database");
        let graph = restored
            .read_provider_backup_graph()
            .expect("restored graph");
        assert_eq!(graph.legacy_imports.runs.len(), 1);
        assert_eq!(
            lettuce_transfer::backup_sql_text(&graph.legacy_imports.runs[0].run, "status"),
            Some("completed")
        );
    }
}
