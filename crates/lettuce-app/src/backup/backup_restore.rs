use std::{
    fmt,
    path::{Path, PathBuf},
};

use lettuce_database::Database;
use lettuce_platform::{
    FilesystemAuthority, ManagedFiles, ManagedRoot, ObjectKey, PlatformError, ReadCapability,
    WriteCapability,
};
use lettuce_settings::{SecretPurpose, SecretRecord, SecretRef, SecretStore};
use lettuce_transfer::{
    BackupConversationArtifact, BackupRestoreAdmission, BackupRestoreAdmissionRepository,
    BackupRestoreAdmissionRequest, BackupRestoreWorkspace, ProviderBackupGraph,
    ProviderBackupRestorePlan, ProviderBackupRestoreWriter, ProviderBackupSecret,
    ProviderBackupSource,
};
use lettuce_types::{OperationId, TimestampMillis};

const ACTIVE_DATABASE_KEY: &str = "active-database";
const DATABASE_DIRECTORY: &str = "databases";
const INITIAL_DATABASE_NAME: &str = "lettuce.sqlite3";
pub(crate) const DATABASE_EXTENSION: &str = ".sqlite3";

#[derive(Clone)]
pub struct AppDatabaseLocation {
    private_persistent: PathBuf,
    files: ManagedFiles,
    directory: lettuce_platform::DatabaseFiles,
    read: ReadCapability,
    write: WriteCapability,
}

impl fmt::Debug for AppDatabaseLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AppDatabaseLocation")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AppDatabaseLocationError {
    #[error("database pointer is corrupt")]
    Corrupt,
    #[error("database files are busy")]
    Busy,
    #[error("database file storage is unavailable")]
    Storage,
    #[error("database file already exists")]
    Exists,
    #[error("database file is in use")]
    InUse,
    #[error("database file was not found")]
    NotFound,
    #[error("database file operation conflicts")]
    Conflict,
    #[error("database location storage failed: {0}")]
    Platform(PlatformError),
}

impl From<PlatformError> for AppDatabaseLocationError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

impl AppDatabaseLocation {
    pub fn new(
        private_persistent: impl Into<PathBuf>,
        authority: &FilesystemAuthority,
    ) -> Result<Self, AppDatabaseLocationError> {
        Ok(Self {
            private_persistent: private_persistent.into(),
            files: authority.managed_files(),
            directory: authority.database_files()?,
            read: authority.read_capability(ManagedRoot::PrivatePersistent)?,
            write: authority.write_capability(ManagedRoot::PrivatePersistent)?,
        })
    }

    pub fn active_path(&self) -> Result<PathBuf, AppDatabaseLocationError> {
        let name = match self
            .files
            .read(&self.read, &ObjectKey::single(ACTIVE_DATABASE_KEY)?)
        {
            Ok(bytes) => String::from_utf8(bytes).map_err(|_| AppDatabaseLocationError::Corrupt)?,
            Err(PlatformError::NotFound) => INITIAL_DATABASE_NAME.to_owned(),
            Err(error) => return Err(error.into()),
        };
        self.database_path(&name)
    }

    pub(crate) fn database_path(&self, name: &str) -> Result<PathBuf, AppDatabaseLocationError> {
        let stem = name
            .strip_suffix(DATABASE_EXTENSION)
            .ok_or(AppDatabaseLocationError::Corrupt)?;
        if stem.is_empty()
            || stem.len() > 64
            || !stem
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-')
        {
            return Err(AppDatabaseLocationError::Corrupt);
        }
        Ok(self.private_persistent.join(DATABASE_DIRECTORY).join(name))
    }

    pub fn other_database_files(
        &self,
        open: &Path,
    ) -> Result<Vec<PathBuf>, AppDatabaseLocationError> {
        let lifecycle = self.acquire_file_lifecycle(true)?;
        let mut paths = Vec::new();
        for file in lifecycle.inventory(open)? {
            let path = self.database_path(&file.file)?;
            if path != open && lifecycle.is_complete(&file.file)? {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    pub(crate) fn activate(&self, name: &str) -> Result<(), AppDatabaseLocationError> {
        self.database_path(name)?;
        let receipt = self.files.write_atomic(
            &self.write,
            ObjectKey::single(ACTIVE_DATABASE_KEY)?,
            name.as_bytes(),
        )?;
        if receipt.parent_sync == lettuce_platform::ParentSyncStatus::Failed {
            return Err(AppDatabaseLocationError::Storage);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct BackupRestoreReceipt {
    pub database_path: PathBuf,
    pub previous_database_path: PathBuf,
    pub admission: BackupRestoreAdmission,
    /// App-wide tokens the backup carried that could not be written; the
    /// restore itself succeeded and the user enters these again.
    pub app_secret_failures: Vec<BackupAppSecretFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupAppSecretFailure {
    pub purpose: SecretPurpose,
    pub stage: BackupAppSecretFailureStage,
    pub error: lettuce_settings::SecretStoreError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupAppSecretFailureStage {
    /// The store could not report whether the device already holds a token.
    Status,
    /// The store refused to write the token.
    Store,
}

#[derive(Debug, thiserror::Error)]
pub enum BackupRestoreError {
    #[error("backup restore was cancelled")]
    Cancelled,
    #[error("backup restore API operation failed")]
    Api(lettuce_contracts::ApiError),
    #[error("backup could not be decoded: {0}")]
    Plan(#[from] lettuce_transfer::ProviderBackupRestorePlanError),
    #[error("backup could not be staged: {0}")]
    Workspace(#[from] lettuce_transfer::BackupRestoreWorkspaceError),
    #[error("backup graph is invalid: {0}")]
    Graph(#[from] lettuce_transfer::ProviderBackupGraphError),
    #[error("database location is unavailable: {0}")]
    Location(#[from] AppDatabaseLocationError),
    #[error("restore target database already exists")]
    TargetExists,
    #[error("restore target directory is unavailable")]
    TargetDirectory,
    #[error("restore database is unavailable: {0}")]
    Database(#[from] lettuce_database::DatabaseError),
    #[error("backup media could not be installed")]
    Media(lettuce_media::MediaStoreError),
    #[error("backup secrets could not be stored")]
    Secret(lettuce_settings::SecretStoreError),
    #[error("backup could not be written: {0}")]
    Restore(#[from] lettuce_transfer::ProviderBackupRestoreWriteError),
    #[error("restored database could not be read back: {0}")]
    ReadBack(#[from] lettuce_transfer::ProviderBackupSourceError),
    #[error("restored database does not match the backup")]
    VerificationFailed,
    #[error("restore admission failed: {0}")]
    Admission(#[from] lettuce_transfer::BackupRestoreAdmissionError),
}

/// Restores a v2 backup into a new database file and switches the active
/// database to it once the restored data reads back equal to the backup.
pub struct BackupRestoreCoordinator<'a, S: ?Sized> {
    location: &'a AppDatabaseLocation,
    workspace_root: &'a Path,
    media_root: &'a Path,
    secrets: &'a S,
}

impl<S: ?Sized> fmt::Debug for BackupRestoreCoordinator<'_, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackupRestoreCoordinator")
            .finish_non_exhaustive()
    }
}

type RestoreCheck<'a> =
    dyn Fn(&str, Option<(&Database, &Path)>) -> Result<(), BackupRestoreError> + Send + Sync + 'a;

impl<'a, S: SecretStore + ?Sized> BackupRestoreCoordinator<'a, S> {
    #[must_use]
    pub const fn new(
        location: &'a AppDatabaseLocation,
        workspace_root: &'a Path,
        media_root: &'a Path,
        secrets: &'a S,
    ) -> Self {
        Self {
            location,
            workspace_root,
            media_root,
            secrets,
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn restore(
        &self,
        restore_id: OperationId,
        backup: impl lettuce_transfer::BackupSource + 'static,
        password: &str,
        restored_at: TimestampMillis,
    ) -> Result<BackupRestoreReceipt, BackupRestoreError> {
        self.restore_controlled(restore_id, backup, password, restored_at, &|_, _| Ok(()))
            .await
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn restore_controlled(
        &self,
        restore_id: OperationId,
        backup: impl lettuce_transfer::BackupSource + 'static,
        password: &str,
        restored_at: TimestampMillis,
        check: &RestoreCheck<'_>,
    ) -> Result<BackupRestoreReceipt, BackupRestoreError> {
        check("decode", None)?;
        let plan = lettuce_transfer::decode_provider_backup_restore_plan(backup, password)?;
        check("stage", None)?;
        let workspace =
            BackupRestoreWorkspace::open(self.workspace_root.join(restore_id.to_string()))?;
        let staging = workspace.stage(&plan)?;
        let admission = lettuce_transfer::current_backup_restore_admission(
            restore_id,
            &plan,
            &staging,
            restored_at,
        )?;
        let lifecycle = self.location.file_lifecycle().await?;
        let previous_database_path = self.location.active_path()?;
        let name = format!("{}{DATABASE_EXTENSION}", OperationId::new());
        let database_path = self.location.database_path(&name)?;
        if database_path
            .try_exists()
            .map_err(|_| BackupRestoreError::TargetDirectory)?
        {
            return Err(BackupRestoreError::TargetExists);
        }
        std::fs::create_dir_all(
            database_path
                .parent()
                .ok_or(BackupRestoreError::TargetDirectory)?,
        )
        .map_err(|_| BackupRestoreError::TargetDirectory)?;
        check("write", None)?;
        lifecycle.begin_file(&name, DatabaseFileKind::Restore, restored_at)?;
        let ((), _media_pin) = lettuce_media::pin_media_objects(|| {
            Ok::<_, std::convert::Infallible>((
                (),
                plan.media
                    .iter()
                    .map(|entry| entry.content_hash.clone())
                    .collect(),
            ))
        })
        .unwrap_or_else(|never| match never {});
        for entry in &plan.media {
            let mut staged = workspace.open_staged_media(&entry.content_hash)?;
            lettuce_media::install_backup_media_object(
                self.media_root,
                &entry.content_hash,
                staged.len(),
                &mut staged,
            )
            .map_err(BackupRestoreError::Media)?;
        }
        drop(workspace);
        let ProviderBackupRestorePlan {
            mut graph,
            secrets,
            app_secrets,
            artifacts,
            ..
        } = plan;
        let secrets = lettuce_transfer::rebind_provider_backup_secrets(&mut graph, secrets)?;
        lettuce_transfer::settle_in_flight_generation(&mut graph);
        lettuce_transfer::canonicalize_and_validate(&mut graph)?;
        let mut written = Vec::new();
        let outcome = self
            .write_database(
                &database_path,
                &graph,
                secrets,
                &artifacts,
                admission,
                &mut written,
                check,
            )
            .await
            .and_then(|admission| {
                check("switch", None)?;
                let cutover = (|| {
                    lifecycle.prepare_cutover(&name, restored_at)?;
                    let database = Database::open(&database_path)?;
                    if previous_database_path
                        .try_exists()
                        .map_err(|_| BackupRestoreError::TargetDirectory)?
                    {
                        database.carry_device_local_state_from(&previous_database_path)?;
                    }
                    check("switch", Some((&database, &database_path)))?;
                    lifecycle.finish_cutover(&name)?;
                    Ok(admission)
                })();
                if cutover.is_err() {
                    lifecycle.recover_reset_preparation()?;
                }
                cutover
            });
        let admission = match outcome {
            Ok(admission) => admission,
            Err(error) => {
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
        let app_secret_failures = self.restore_app_secrets(app_secrets).await;
        Ok(BackupRestoreReceipt {
            database_path,
            previous_database_path,
            admission,
            app_secret_failures,
        })
    }

    /// Writes each backed-up app-wide token only where this device has none,
    /// so a restore never replaces a token entered here. The restore has
    /// already switched databases, so a token that cannot be checked or
    /// written is returned in the receipt instead of failing the restore.
    async fn restore_app_secrets(
        &self,
        app_secrets: Vec<ProviderBackupSecret>,
    ) -> Vec<BackupAppSecretFailure> {
        let mut failures = Vec::new();
        for secret in app_secrets {
            match self
                .secrets
                .status(&secret.reference, &secret.purpose)
                .await
            {
                Ok(status) if status.state == lettuce_settings::SecretState::Missing => {}
                Ok(_) => continue,
                Err(error) => {
                    failures.push(BackupAppSecretFailure {
                        purpose: secret.purpose,
                        stage: BackupAppSecretFailureStage::Status,
                        error,
                    });
                    continue;
                }
            }
            let purpose = secret.purpose.clone();
            if let Err(error) = self
                .secrets
                .put(
                    SecretRecord::new(secret.reference, secret.purpose),
                    secret.value,
                    None,
                )
                .await
            {
                failures.push(BackupAppSecretFailure {
                    purpose,
                    stage: BackupAppSecretFailureStage::Store,
                    error,
                });
            }
        }
        if !failures.is_empty() {
            tracing::warn!(
                count = failures.len(),
                "restored backup app tokens could not be stored"
            );
        }
        failures
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_database(
        &self,
        database_path: &Path,
        graph: &ProviderBackupGraph,
        secrets: Vec<ProviderBackupSecret>,
        artifacts: &[BackupConversationArtifact],
        admission: BackupRestoreAdmissionRequest,
        written: &mut Vec<(SecretRef, SecretPurpose)>,
        check: &RestoreCheck<'_>,
    ) -> Result<BackupRestoreAdmission, BackupRestoreError> {
        for secret in secrets {
            self.secrets
                .put(
                    SecretRecord::new(secret.reference, secret.purpose.clone()),
                    secret.value,
                    None,
                )
                .await
                .map_err(BackupRestoreError::Secret)?;
            written.push((secret.reference, secret.purpose));
        }
        let database = Database::open(database_path)?;
        database.restore_provider_backup_graph(graph, artifacts)?;
        check("verify", None)?;
        let mut restored = database.read_provider_backup_graph()?;
        lettuce_transfer::canonicalize_and_validate(&mut restored)?;
        if !lettuce_transfer::restored_graph_matches(graph, &restored) {
            return Err(BackupRestoreError::VerificationFailed);
        }
        Ok(database.admit_backup_restore(admission)?)
    }
}

/// Exports a database without conversations, restores it into an empty one
/// and asserts the restored graph reads back equal.
#[cfg(test)]
pub(crate) fn assert_backup_round_trip(database: &Database) -> ProviderBackupGraph {
    let mut graph = database.read_provider_backup_graph().expect("export graph");
    lettuce_transfer::canonicalize_and_validate(&mut graph).expect("canonical graph");
    lettuce_transfer::settle_in_flight_generation(&mut graph);
    lettuce_transfer::canonicalize_and_validate(&mut graph).expect("settled graph");
    assert!(
        lettuce_transfer::provider_backup_artifact_requirements(&graph)
            .expect("artifact requirements")
            .is_empty()
    );
    let restored = Database::open_in_memory().expect("restore target");
    restored
        .restore_provider_backup_graph(&graph, &[])
        .expect("restore graph");
    let mut round_trip = restored
        .read_provider_backup_graph()
        .expect("read restored graph");
    lettuce_transfer::canonicalize_and_validate(&mut round_trip).expect("canonical restored graph");
    assert_eq!(round_trip, graph);
    graph
}

#[cfg(test)]
#[path = "database_files_tests.rs"]
mod database_files_tests;

#[path = "database_files.rs"]
mod database_files;
pub use database_files::{AppDatabaseFile, DatabaseFileKind, DatabaseFileLifecycle};
