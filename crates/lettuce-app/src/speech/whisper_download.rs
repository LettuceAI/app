use std::{path::Path, time::Duration};

use async_trait::async_trait;
use lettuce_jobs::{
    BytesProgress, CancellationPolicy, CancellationReason, Claim, IdempotencyKey, JobError,
    JobErrorCode, JobKind, JobMutation, JobOutcome, JobPriority, JobSnapshot, JobState, JobStore,
    JobSubject, OutcomeRef, ProgressSnapshot, RecoveryPolicy, ResourceAvailability, ResourceClass,
    StageSnapshot, StoreError, SubjectKind, WorkerId, handle::JobHandle,
};
use lettuce_model_hub::{
    InstalledWhisperManifest, RemoteWhisperModel, WhisperDownloadSession,
    WhisperInstallPreparation, WhisperInstallStore, WhisperModelError, WhisperModelRepository,
    WhisperModelRepositoryError,
};
use lettuce_network::{ArtifactDownloadClient, ArtifactDownloadError, ArtifactDownloadStream};
use lettuce_types::{AssetId, JobId, TimestampMillis};
use uuid::Uuid;

pub const WHISPER_REPOSITORY: &str = "ggerganov/whisper.cpp";
const PROGRESS_INTERVAL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WhisperDownloadSourceError {
    #[error("Whisper download transport failed")]
    Transport,
    #[error("Whisper download response is invalid")]
    InvalidResponse,
    /// Hugging Face refused the file with `status`.
    #[error("the download was refused with status {status}")]
    Refused { status: u16, signed_in: bool },
}

#[async_trait]
pub trait WhisperDownloadBody: Send {
    fn start(&self) -> u64;
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, WhisperDownloadSourceError>;
}

#[async_trait]
pub trait WhisperDownloadSource: Send + Sync {
    async fn open(
        &self,
        model: &RemoteWhisperModel,
        offset: u64,
    ) -> Result<Box<dyn WhisperDownloadBody>, WhisperDownloadSourceError>;
}

#[derive(Debug, Clone)]
pub struct HuggingFaceWhisperDownloadSource {
    client: ArtifactDownloadClient,
}

impl HuggingFaceWhisperDownloadSource {
    pub fn new() -> Result<Self, ArtifactDownloadError> {
        ArtifactDownloadClient::new().map(|client| Self { client })
    }
}

#[async_trait]
impl WhisperDownloadSource for HuggingFaceWhisperDownloadSource {
    async fn open(
        &self,
        model: &RemoteWhisperModel,
        offset: u64,
    ) -> Result<Box<dyn WhisperDownloadBody>, WhisperDownloadSourceError> {
        let url = lettuce_model_hub::pinned_resolve_url(
            WHISPER_REPOSITORY,
            &model.source_revision,
            &model.filename,
        )
        .map_err(|error| {
            tracing::warn!(%error, "pinned download url could not be built");
            map_source_error(ArtifactDownloadError::InvalidRequest {
                reason: "pinned download url could not be built",
            })
        })?;
        self.client
            .open_hugging_face(&url, offset, model.byte_size)
            .await
            .map(|stream| Box::new(stream) as Box<dyn WhisperDownloadBody>)
            .map_err(map_source_error)
    }
}

#[async_trait]
impl WhisperDownloadBody for ArtifactDownloadStream {
    fn start(&self) -> u64 {
        ArtifactDownloadStream::start(self)
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, WhisperDownloadSourceError> {
        ArtifactDownloadStream::next_chunk(self)
            .await
            .map_err(map_source_error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperDownloadAdmission {
    pub model: RemoteWhisperModel,
    pub job: JobSnapshot,
    pub created: bool,
}

#[derive(Debug)]
pub struct WhisperDownloadClaimedWork {
    pub model: RemoteWhisperModel,
    pub claim: Claim,
    pub handle: JobHandle,
    pub job: JobSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperDownloadSuccess {
    pub manifest: InstalledWhisperManifest,
    pub job: JobSnapshot,
    pub replayed: bool,
}

#[derive(Debug)]
pub enum WhisperDownloadRunResult {
    Succeeded(WhisperDownloadSuccess),
    Cancelled {
        error: WhisperDownloadError,
        job: JobSnapshot,
    },
    Failed {
        error: WhisperDownloadError,
        job: JobSnapshot,
    },
    RetryScheduled {
        error: WhisperDownloadError,
        job: JobSnapshot,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum WhisperDownloadError {
    #[error("Whisper model is invalid: {0}")]
    Model(#[from] WhisperModelError),
    #[error("Whisper model persistence failed: {0}")]
    Repository(#[from] WhisperModelRepositoryError),
    #[error("Whisper download failed: {0}")]
    Source(#[from] WhisperDownloadSourceError),
    #[error("Whisper download job failed: {0}")]
    Jobs(#[from] StoreError),
    #[error("Whisper download work is inconsistent: {reason}")]
    InvalidWork { reason: &'static str },
    #[error("Whisper download was cancelled")]
    Cancelled,
}

#[derive(Debug)]
pub struct WhisperDownloadCoordinator<'a, R: ?Sized, J: ?Sized> {
    repository: &'a R,
    jobs: &'a J,
    installs: WhisperInstallStore,
}

impl<'a, R: ?Sized, J: ?Sized> WhisperDownloadCoordinator<'a, R, J> {
    pub fn new(
        repository: &'a R,
        jobs: &'a J,
        install_root: impl AsRef<Path>,
    ) -> Result<Self, WhisperDownloadError> {
        Ok(Self {
            repository,
            jobs,
            installs: WhisperInstallStore::open(install_root)?,
        })
    }
}

impl<R: WhisperModelRepository + ?Sized, J: JobStore + ?Sized>
    WhisperDownloadCoordinator<'_, R, J>
{
    pub fn admit(
        &self,
        model: RemoteWhisperModel,
    ) -> Result<WhisperDownloadAdmission, WhisperDownloadError> {
        model.validate()?;
        let asset_id = download_asset_id(&model);
        let subject =
            JobSubject::new(SubjectKind::ArtifactInstall, asset_id.to_string()).map_err(|_| {
                WhisperDownloadError::InvalidWork {
                    reason: "the install asset id is not a valid job subject",
                }
            })?;
        let mut key = format!("whisper-install-{asset_id}");
        for _ in 0..64 {
            let admitted = self.jobs.create_or_get(
                lettuce_jobs::JobSpec::new(
                    JobKind::ArtifactInstall,
                    subject.clone(),
                    OutcomeRef::ArtifactInstallation(asset_id),
                )
                .with_idempotency_key(IdempotencyKey::new(key).map_err(|_| {
                    WhisperDownloadError::InvalidWork {
                        reason: "the install key is not a valid idempotency key",
                    }
                })?)
                .with_priority(JobPriority::Interactive)
                .with_resources(vec![
                    ResourceClass::Network,
                    ResourceClass::DiskRead,
                    ResourceClass::DiskWrite,
                    ResourceClass::Cpu,
                ])
                .with_policies(
                    RecoveryPolicy::Resume,
                    CancellationPolicy::UntilIrreversibleStage,
                ),
            )?;
            validate_job(&admitted.job, &model)?;
            let installed = admitted.job.state == JobState::Succeeded
                && self
                    .repository
                    .get_whisper_model(&model.model_id)?
                    .is_some_and(|manifest| manifest.verify().is_ok());
            if !admitted.job.state.is_terminal() || installed {
                return Ok(WhisperDownloadAdmission {
                    model,
                    job: admitted.job,
                    created: admitted.created,
                });
            }
            key = format!("whisper-install-{asset_id}-after-{}", admitted.job.id);
        }
        Err(WhisperDownloadError::InvalidWork {
            reason: "no free idempotency key was found for the install",
        })
    }

    pub fn claim(
        &self,
        model: RemoteWhisperModel,
        job_id: JobId,
        worker_id: WorkerId,
        now: TimestampMillis,
        lease_for: Duration,
        allowed: &ResourceAvailability,
    ) -> Result<Option<WhisperDownloadClaimedWork>, WhisperDownloadError> {
        model.validate()?;
        let job = self
            .jobs
            .get(job_id)?
            .ok_or(WhisperDownloadError::InvalidWork {
                reason: "the job is missing from the store",
            })?;
        validate_job(&job, &model)?;
        if job.state == JobState::Succeeded {
            return Ok(None);
        }
        let at = now.max(job.updated_at);
        let Some(claim) = self.jobs.claim(job_id, worker_id, at, lease_for, allowed)? else {
            return Ok(None);
        };
        let handle = JobHandle::new(job_id);
        self.jobs.append_and_transition(JobMutation::Start {
            claim: claim.claim.clone(),
            at,
        })?;
        let job = self.jobs.append_and_transition(JobMutation::StageChanged {
            claim: claim.claim.clone(),
            stage: StageSnapshot::new("download", false).expect("constant stage is valid"),
            at,
        })?;
        Ok(Some(WhisperDownloadClaimedWork {
            model,
            claim,
            handle,
            job,
        }))
    }

    pub fn replay(
        &self,
        model: &RemoteWhisperModel,
        job_id: JobId,
    ) -> Result<Option<WhisperDownloadSuccess>, WhisperDownloadError> {
        let job = self
            .jobs
            .get(job_id)?
            .ok_or(WhisperDownloadError::InvalidWork {
                reason: "the job is missing from the store",
            })?;
        validate_job(&job, model)?;
        if job.state != JobState::Succeeded {
            return Ok(None);
        }
        let manifest = self.repository.get_whisper_model(&model.model_id)?.ok_or(
            WhisperDownloadError::InvalidWork {
                reason: "the whisper model is not in the catalog",
            },
        )?;
        Ok(Some(WhisperDownloadSuccess {
            manifest,
            job,
            replayed: true,
        }))
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run<S: WhisperDownloadSource + ?Sized>(
        &self,
        work: WhisperDownloadClaimedWork,
        source: &S,
        cancellation_reason: CancellationReason,
        now: TimestampMillis,
    ) -> Result<WhisperDownloadRunResult, WhisperDownloadError> {
        validate_job(&work.job, &work.model)?;
        if work.job.state != JobState::Running
            || work.claim.claim.job_id != work.job.id
            || work.handle.id() != work.job.id
        {
            return Err(WhisperDownloadError::InvalidWork {
                reason: "claimed work does not match its running job, claim or handle",
            });
        }
        let outcome = self.execute(&work, source, now).await;
        match outcome {
            Ok((manifest, replayed)) => self.finish_success(work, manifest, replayed, now),
            Err(error)
                if matches!(error, WhisperDownloadError::Cancelled)
                    || work.handle.cancellation_token().is_cancelled() =>
            {
                self.finish_cancellation(work, error, cancellation_reason, now)
            }
            Err(error) => self.finish_error(work, error, now),
        }
    }

    async fn execute<S: WhisperDownloadSource + ?Sized>(
        &self,
        work: &WhisperDownloadClaimedWork,
        source: &S,
        now: TimestampMillis,
    ) -> Result<(InstalledWhisperManifest, bool), WhisperDownloadError> {
        check_cancelled(&work.handle)?;
        if let Some(manifest) = self.repository.get_whisper_model(&work.model.model_id)? {
            if manifest.verify().is_ok() {
                return Ok((manifest, true));
            }
            self.forget_broken(&manifest)?;
        }
        let preparation = self
            .installs
            .prepare(work.model.clone(), work.job.created_at)?;
        let manifest = match preparation {
            WhisperInstallPreparation::Installed(manifest) => manifest,
            WhisperInstallPreparation::Download(mut download) => {
                let cancellation = work.handle.cancellation_token();
                let result = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => Err(WhisperDownloadError::Cancelled),
                    result = self.download(work, source, &mut download, now) => result,
                };
                if let Err(error) = result {
                    if abandons_partial(&error, &work.handle)
                        && let Err(discard) = download.discard()
                    {
                        tracing::warn!(error = %discard, "failed to remove a Whisper partial download");
                    }
                    return Err(error);
                }
                check_cancelled(&work.handle)?;
                self.jobs.append_and_transition(JobMutation::StageChanged {
                    claim: work.claim.claim.clone(),
                    stage: StageSnapshot::new("install", true).expect("constant stage is valid"),
                    at: now.max(work.job.updated_at),
                })?;
                download.finish()?
            }
        };
        let manifest = self.repository.admit_whisper_model(manifest)?;
        Ok((manifest, false))
    }

    async fn download<S: WhisperDownloadSource + ?Sized>(
        &self,
        work: &WhisperDownloadClaimedWork,
        source: &S,
        download: &mut WhisperDownloadSession,
        now: TimestampMillis,
    ) -> Result<(), WhisperDownloadError> {
        if download.offset() == work.model.byte_size {
            return Ok(());
        }
        let mut body = source.open(&work.model, download.offset()).await?;
        if body.start() != download.offset() {
            if body.start() != 0 {
                return Err(WhisperDownloadSourceError::InvalidResponse.into());
            }
            download.restart()?;
        }
        let mut reported = download.offset();
        self.report_progress(work, reported, now)?;
        while let Some(chunk) = body.next_chunk().await? {
            check_cancelled(&work.handle)?;
            let completed = download.append(&chunk)?;
            if completed == work.model.byte_size
                || completed.saturating_sub(reported) >= PROGRESS_INTERVAL_BYTES
            {
                self.report_progress(work, completed, now)?;
                reported = completed;
            }
        }
        if download.offset() != work.model.byte_size {
            return Err(WhisperDownloadSourceError::Transport.into());
        }
        Ok(())
    }

    /// Drops a stored model whose file is gone or no longer its installed
    /// size, deleting the file when it is inside the managed folder, so the
    /// download installs it again.
    fn forget_broken(
        &self,
        manifest: &InstalledWhisperManifest,
    ) -> Result<(), WhisperDownloadError> {
        if self.installs.validate_managed(manifest).is_ok() {
            self.installs.remove_managed(manifest)?;
        }
        self.repository.remove_whisper_model(manifest)?;
        Ok(())
    }

    fn report_progress(
        &self,
        work: &WhisperDownloadClaimedWork,
        completed: u64,
        now: TimestampMillis,
    ) -> Result<(), WhisperDownloadError> {
        self.jobs.append_and_transition(JobMutation::Progress {
            claim: work.claim.claim.clone(),
            progress: ProgressSnapshot {
                bytes: Some(
                    BytesProgress::new(completed, Some(work.model.byte_size)).map_err(|_| {
                        WhisperDownloadError::InvalidWork {
                            reason: "the completed bytes exceed the total bytes",
                        }
                    })?,
                ),
                ..ProgressSnapshot::default()
            },
            at: now.max(work.job.updated_at),
        })?;
        Ok(())
    }

    fn finish_success(
        &self,
        work: WhisperDownloadClaimedWork,
        manifest: InstalledWhisperManifest,
        replayed: bool,
        now: TimestampMillis,
    ) -> Result<WhisperDownloadRunResult, WhisperDownloadError> {
        let job = self.jobs.append_and_transition(JobMutation::Succeed {
            claim: work.claim.claim,
            outcome: JobOutcome::Success {
                result_ref: OutcomeRef::ArtifactInstallation(download_asset_id(&work.model)),
            },
            at: now.max(work.job.updated_at),
        })?;
        Ok(WhisperDownloadRunResult::Succeeded(
            WhisperDownloadSuccess {
                manifest,
                job,
                replayed,
            },
        ))
    }

    fn finish_cancellation(
        &self,
        work: WhisperDownloadClaimedWork,
        error: WhisperDownloadError,
        reason: CancellationReason,
        now: TimestampMillis,
    ) -> Result<WhisperDownloadRunResult, WhisperDownloadError> {
        let at = now.max(work.job.updated_at);
        self.jobs
            .append_and_transition(JobMutation::RequestCancellation {
                id: work.job.id,
                reason,
                at,
            })?;
        self.jobs
            .append_and_transition(JobMutation::RequestCleanup {
                claim: work.claim.claim.clone(),
                at,
            })?;
        let job = self
            .jobs
            .append_and_transition(JobMutation::FinishCancellation {
                claim: work.claim.claim,
                at,
            })?;
        Ok(WhisperDownloadRunResult::Cancelled { error, job })
    }

    fn finish_error(
        &self,
        work: WhisperDownloadClaimedWork,
        error: WhisperDownloadError,
        now: TimestampMillis,
    ) -> Result<WhisperDownloadRunResult, WhisperDownloadError> {
        let at = now.max(work.job.updated_at);
        let (code, retryable, label) = classify_error(&error);
        if retryable && crate::speech_retry_allowed(work.claim.claim.attempt.get()) {
            let job = self
                .jobs
                .append_and_transition(JobMutation::RetryScheduled {
                    claim: work.claim.claim,
                    at,
                })?;
            return Ok(WhisperDownloadRunResult::RetryScheduled { error, job });
        }
        let job = self.jobs.append_and_transition(JobMutation::Fail {
            claim: work.claim.claim,
            error: JobError::new(code, false, label)
                .expect("constant download error label is valid"),
            at,
        })?;
        Ok(WhisperDownloadRunResult::Failed { error, job })
    }
}

fn check_cancelled(handle: &JobHandle) -> Result<(), WhisperDownloadError> {
    if handle.cancellation_token().is_cancelled() {
        Err(WhisperDownloadError::Cancelled)
    } else {
        Ok(())
    }
}

/// A cancelled download, or one that failed for good, leaves no partial
/// file behind; a retried one resumes from it.
fn abandons_partial(error: &WhisperDownloadError, handle: &JobHandle) -> bool {
    matches!(error, WhisperDownloadError::Cancelled)
        || handle.cancellation_token().is_cancelled()
        || !classify_error(error).1
}

fn validate_job(job: &JobSnapshot, model: &RemoteWhisperModel) -> Result<(), WhisperDownloadError> {
    let asset_id = download_asset_id(model);
    if job.kind != JobKind::ArtifactInstall
        || job.subject.kind != SubjectKind::ArtifactInstall
        || job.subject.id.as_str() != asset_id.to_string()
        || (job.state == JobState::Succeeded
            && job.outcome.as_ref()
                != Some(&JobOutcome::Success {
                    result_ref: OutcomeRef::ArtifactInstallation(asset_id),
                }))
    {
        return Err(WhisperDownloadError::InvalidWork {
            reason: "the job did not succeed for this asset",
        });
    }
    Ok(())
}

fn download_asset_id(model: &RemoteWhisperModel) -> AssetId {
    let identity = format!(
        "whisper\0{}\0{}\0{}\0{}",
        model.model_id, model.source_revision, model.byte_size, model.sha256
    );
    AssetId::from_uuid(Uuid::new_v5(&Uuid::NAMESPACE_URL, identity.as_bytes()))
}

fn map_source_error(error: ArtifactDownloadError) -> WhisperDownloadSourceError {
    match error {
        ArtifactDownloadError::Transport { .. } | ArtifactDownloadError::TimedOut => {
            WhisperDownloadSourceError::Transport
        }
        ArtifactDownloadError::InvalidRequest { .. }
        | ArtifactDownloadError::InvalidResponse { .. } => {
            WhisperDownloadSourceError::InvalidResponse
        }
        ArtifactDownloadError::Refused { status, signed_in } => {
            WhisperDownloadSourceError::Refused { status, signed_in }
        }
    }
}

fn classify_error(error: &WhisperDownloadError) -> (JobErrorCode, bool, &'static str) {
    match error {
        WhisperDownloadError::Source(WhisperDownloadSourceError::Transport) => (
            JobErrorCode::ResourceUnavailable,
            true,
            "download unavailable",
        ),
        WhisperDownloadError::Model(WhisperModelError::Unreadable { .. })
        | WhisperDownloadError::Repository(WhisperModelRepositoryError::Storage { .. }) => (
            JobErrorCode::StorageFailure,
            true,
            "download storage unavailable",
        ),
        WhisperDownloadError::Source(WhisperDownloadSourceError::Refused { status, signed_in }) => {
            crate::hf_refusal_job_error(*status, *signed_in).unwrap_or((
                JobErrorCode::IntegrityFailure,
                false,
                "download integrity failed",
            ))
        }
        WhisperDownloadError::Model(WhisperModelError::Mismatch { .. })
        | WhisperDownloadError::Source(WhisperDownloadSourceError::InvalidResponse) => (
            JobErrorCode::IntegrityFailure,
            false,
            "download integrity failed",
        ),
        WhisperDownloadError::Cancelled => (JobErrorCode::Cancelled, false, "download cancelled"),
        WhisperDownloadError::Jobs(StoreError::StaleLease | StoreError::LeaseExpired) => {
            (JobErrorCode::LeaseLost, true, "download lease lost")
        }
        _ => (
            JobErrorCode::InvalidInput,
            false,
            "download input is invalid",
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use super::*;
    use lettuce_database::Database;
    use lettuce_jobs::{JobStore, events::JobEvent};

    #[test]
    fn a_refused_download_fails_with_the_hugging_face_reason() {
        let refused = |status| {
            classify_error(&WhisperDownloadError::Source(
                WhisperDownloadSourceError::Refused {
                    status,
                    signed_in: false,
                },
            ))
        };
        assert_eq!(
            refused(403),
            (JobErrorCode::Authentication, false, "hf-gated")
        );
        assert_eq!(
            refused(429),
            (JobErrorCode::ResourceUnavailable, true, "hf-rate-limited")
        );
        assert_eq!(
            refused(500),
            (
                JobErrorCode::IntegrityFailure,
                false,
                "download integrity failed"
            )
        );
    }

    #[derive(Debug)]
    struct FixtureSource {
        bytes: Vec<u8>,
        fail_after_first_chunk: bool,
        offsets: Mutex<Vec<u64>>,
    }

    #[derive(Debug)]
    struct FixtureBody {
        start: u64,
        chunks: VecDeque<Result<Vec<u8>, WhisperDownloadSourceError>>,
    }

    #[async_trait]
    impl WhisperDownloadSource for FixtureSource {
        async fn open(
            &self,
            _model: &RemoteWhisperModel,
            offset: u64,
        ) -> Result<Box<dyn WhisperDownloadBody>, WhisperDownloadSourceError> {
            self.offsets.lock().expect("offsets").push(offset);
            let remaining = self.bytes[offset as usize..].to_vec();
            let chunks = if self.fail_after_first_chunk {
                let split = remaining.len().min(5);
                VecDeque::from([
                    Ok(remaining[..split].to_vec()),
                    Err(WhisperDownloadSourceError::Transport),
                ])
            } else {
                VecDeque::from([Ok(remaining)])
            };
            Ok(Box::new(FixtureBody {
                start: offset,
                chunks,
            }))
        }
    }

    #[async_trait]
    impl WhisperDownloadBody for FixtureBody {
        fn start(&self) -> u64 {
            self.start
        }

        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, WhisperDownloadSourceError> {
            self.chunks.pop_front().transpose()
        }
    }

    #[tokio::test]
    async fn resumes_partial_download_installs_once_and_replays_without_network() {
        let root = std::env::temp_dir().join(format!("whisper-job-{}", JobId::new()));
        std::fs::create_dir_all(&root).expect("root");
        let database_path = root.join("jobs.sqlite3");
        let install_root = root.join("models");
        let bytes = b"downloaded model bytes".to_vec();
        let model = RemoteWhisperModel::pinned(
            "ggml-base.bin",
            "ab".repeat(20),
            bytes.len() as u64,
            "ed68e1b9289be4deda8384e06007e492ff725196fba29d1c78ea3280bfa9690c",
        )
        .expect("remote model");
        let job_id;
        {
            let database = Database::open(&database_path).expect("database");
            let coordinator = WhisperDownloadCoordinator::new(&database, &database, &install_root)
                .expect("coordinator");
            let admitted = coordinator.admit(model.clone()).expect("admission");
            job_id = admitted.job.id;
            let work = coordinator
                .claim(
                    model.clone(),
                    job_id,
                    WorkerId::new(),
                    TimestampMillis::new(10),
                    Duration::from_secs(60),
                    &ResourceAvailability::all(),
                )
                .expect("claim")
                .expect("work");
            let source = FixtureSource {
                bytes: bytes.clone(),
                fail_after_first_chunk: true,
                offsets: Mutex::new(Vec::new()),
            };
            let result = coordinator
                .run(
                    work,
                    &source,
                    CancellationReason::User,
                    TimestampMillis::new(11),
                )
                .await
                .expect("run");
            assert!(matches!(
                result,
                WhisperDownloadRunResult::RetryScheduled { .. }
            ));
        }

        let database = Database::open(&database_path).expect("reopen database");
        let coordinator = WhisperDownloadCoordinator::new(&database, &database, &install_root)
            .expect("reopened coordinator");
        assert!(
            !coordinator
                .admit(model.clone())
                .expect("replay admission")
                .created
        );
        let work = coordinator
            .claim(
                model.clone(),
                job_id,
                WorkerId::new(),
                TimestampMillis::new(12),
                Duration::from_secs(60),
                &ResourceAvailability::all(),
            )
            .expect("reclaim")
            .expect("reclaimed work");
        let source = FixtureSource {
            bytes: bytes.clone(),
            fail_after_first_chunk: false,
            offsets: Mutex::new(Vec::new()),
        };
        let result = coordinator
            .run(
                work,
                &source,
                CancellationReason::User,
                TimestampMillis::new(13),
            )
            .await
            .expect("resumed run");
        let WhisperDownloadRunResult::Succeeded(success) = result else {
            panic!("expected success");
        };
        assert!(!success.replayed);
        assert_eq!(*source.offsets.lock().expect("offsets"), vec![5]);
        assert_eq!(
            std::fs::read(install_root.join("base/ggml-base.bin")).expect("installed bytes"),
            bytes
        );
        success.manifest.verify().expect("verified manifest");
        assert!(
            coordinator
                .replay(&model, job_id)
                .expect("replay")
                .is_some_and(|value| value.replayed)
        );
        let events = JobStore::events_since(&database, job_id, None, 100).expect("events");
        assert!(events.iter().any(|event| {
            matches!(
                &event.event,
                JobEvent::Progressed { progress }
                    if progress.bytes.as_ref().is_some_and(|value| value.completed == 5)
            )
        }));
        drop(coordinator);
        drop(database);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_stalled_speech_download() {
        struct Stalled(JobHandle);

        #[async_trait]
        impl WhisperDownloadSource for Stalled {
            async fn open(
                &self,
                _: &RemoteWhisperModel,
                _: u64,
            ) -> Result<Box<dyn WhisperDownloadBody>, WhisperDownloadSourceError> {
                self.0.request_cancel();
                std::future::pending().await
            }
        }

        let root = std::env::temp_dir().join(format!("whisper-stalled-{}", JobId::new()));
        let database = Database::open_in_memory().expect("database");
        let bytes = b"model".to_vec();
        let model = RemoteWhisperModel::pinned(
            "ggml-tiny.bin",
            "ab".repeat(20),
            bytes.len() as u64,
            "9372c470eeadd5ecd9c3c74c2b3cb633f8e2f2fad799250a0f70d652b6b825e4",
        )
        .expect("remote model");
        let coordinator =
            WhisperDownloadCoordinator::new(&database, &database, &root).expect("coordinator");
        let admitted = coordinator.admit(model.clone()).expect("admission");
        let work = coordinator
            .claim(
                model,
                admitted.job.id,
                WorkerId::new(),
                TimestampMillis::new(10),
                Duration::from_secs(60),
                &ResourceAvailability::all(),
            )
            .expect("claim")
            .expect("work");
        let source = Stalled(work.handle.clone());
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            coordinator.run(
                work,
                &source,
                CancellationReason::User,
                TimestampMillis::new(11),
            ),
        )
        .await
        .expect("cancel before the source responds")
        .expect("run");
        assert!(
            matches!(result, WhisperDownloadRunResult::Cancelled { job, .. } if job.state == JobState::Cancelled)
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn cancellation_before_transfer_keeps_job_and_install_consistent() {
        let root = std::env::temp_dir().join(format!("whisper-cancel-{}", JobId::new()));
        let database = Database::open_in_memory().expect("database");
        let bytes = b"model".to_vec();
        let model = RemoteWhisperModel::pinned(
            "ggml-tiny.bin",
            "ab".repeat(20),
            bytes.len() as u64,
            "9372c470eeadd5ecd9c3c74c2b3cb633f8e2f2fad799250a0f70d652b6b825e4",
        )
        .expect("remote model");
        let coordinator =
            WhisperDownloadCoordinator::new(&database, &database, &root).expect("coordinator");
        let admitted = coordinator.admit(model.clone()).expect("admission");
        let work = coordinator
            .claim(
                model,
                admitted.job.id,
                WorkerId::new(),
                TimestampMillis::new(10),
                Duration::from_secs(60),
                &ResourceAvailability::all(),
            )
            .expect("claim")
            .expect("work");
        work.handle.request_cancel();
        let source = FixtureSource {
            bytes,
            fail_after_first_chunk: false,
            offsets: Mutex::new(Vec::new()),
        };
        let result = coordinator
            .run(
                work,
                &source,
                CancellationReason::User,
                TimestampMillis::new(11),
            )
            .await
            .expect("cancelled run");
        assert!(matches!(
            result,
            WhisperDownloadRunResult::Cancelled { job, .. } if job.state == JobState::Cancelled
        ));
        assert!(source.offsets.lock().expect("offsets").is_empty());
        assert!(!root.join("tiny/ggml-tiny.bin").exists());
        let retried = coordinator
            .admit(
                RemoteWhisperModel::pinned(
                    "ggml-tiny.bin",
                    "ab".repeat(20),
                    5,
                    "9372c470eeadd5ecd9c3c74c2b3cb633f8e2f2fad799250a0f70d652b6b825e4",
                )
                .expect("remote model"),
            )
            .expect("admit again after cancellation");
        assert!(retried.created);
        assert_ne!(retried.job.id, admitted.job.id);
        assert_eq!(retried.job.state, JobState::Queued);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn run_to_end(
        coordinator: &WhisperDownloadCoordinator<'_, Database, Database>,
        model: &RemoteWhisperModel,
        source: &FixtureSource,
    ) -> WhisperDownloadRunResult {
        let admitted = coordinator.admit(model.clone()).expect("admission");
        let work = coordinator
            .claim(
                model.clone(),
                admitted.job.id,
                WorkerId::new(),
                TimestampMillis::new(10),
                Duration::from_secs(60),
                &ResourceAvailability::all(),
            )
            .expect("claim")
            .expect("work");
        coordinator
            .run(
                work,
                source,
                CancellationReason::User,
                TimestampMillis::new(11),
            )
            .await
            .expect("run")
    }

    #[tokio::test]
    async fn a_missing_whisper_file_can_be_downloaded_again_at_the_same_revision() {
        let root = std::env::temp_dir().join(format!("whisper-reinstall-{}", JobId::new()));
        let database = Database::open_in_memory().expect("database");
        let coordinator =
            WhisperDownloadCoordinator::new(&database, &database, &root).expect("coordinator");
        let source = FixtureSource {
            bytes: b"downloaded model bytes".to_vec(),
            fail_after_first_chunk: false,
            offsets: Mutex::new(Vec::new()),
        };
        let model = RemoteWhisperModel::pinned(
            "ggml-base.bin",
            "ab".repeat(20),
            source.bytes.len() as u64,
            "ed68e1b9289be4deda8384e06007e492ff725196fba29d1c78ea3280bfa9690c",
        )
        .expect("model");
        let WhisperDownloadRunResult::Succeeded(first) =
            run_to_end(&coordinator, &model, &source).await
        else {
            panic!("first install");
        };
        assert_eq!(
            coordinator.admit(model.clone()).expect("replay").job.id,
            first.job.id
        );
        std::fs::remove_file(&first.manifest.model.path).expect("remove");
        let WhisperDownloadRunResult::Succeeded(second) =
            run_to_end(&coordinator, &model, &source).await
        else {
            panic!("reinstall");
        };
        assert_ne!(first.job.id, second.job.id);
        assert_eq!(
            std::fs::read(second.manifest.model.path).expect("file"),
            source.bytes
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn a_complete_partial_installs_without_a_range_request_and_a_moved_head_replays() {
        let root = std::env::temp_dir().join(format!("whisper-complete-{}", JobId::new()));
        let database = Database::open_in_memory().expect("database");
        let bytes = b"downloaded model bytes".to_vec();
        let model = RemoteWhisperModel::pinned(
            "ggml-base.bin",
            "ab".repeat(20),
            bytes.len() as u64,
            "ed68e1b9289be4deda8384e06007e492ff725196fba29d1c78ea3280bfa9690c",
        )
        .expect("remote model");
        let WhisperInstallPreparation::Download(mut partial) = WhisperInstallStore::open(&root)
            .expect("store")
            .prepare(model.clone(), TimestampMillis::new(10))
            .expect("prepare")
        else {
            panic!("expected a partial download");
        };
        partial.append(&bytes).expect("complete partial");
        drop(partial);
        let coordinator =
            WhisperDownloadCoordinator::new(&database, &database, &root).expect("coordinator");
        let source = FixtureSource {
            bytes: bytes.clone(),
            fail_after_first_chunk: false,
            offsets: Mutex::new(Vec::new()),
        };
        let WhisperDownloadRunResult::Succeeded(success) =
            run_to_end(&coordinator, &model, &source).await
        else {
            panic!("expected success");
        };
        assert!(!success.replayed);
        assert!(source.offsets.lock().expect("offsets").is_empty());

        let moved = RemoteWhisperModel::pinned(
            "ggml-base.bin",
            "cd".repeat(20),
            bytes.len() as u64,
            "ed68e1b9289be4deda8384e06007e492ff725196fba29d1c78ea3280bfa9690c",
        )
        .expect("moved head");
        let WhisperDownloadRunResult::Succeeded(replayed) =
            run_to_end(&coordinator, &moved, &source).await
        else {
            panic!("expected the installed model");
        };
        assert!(replayed.replayed);
        assert_eq!(replayed.manifest, success.manifest);

        std::fs::write(&success.manifest.model.path, b"short").expect("truncate model");
        let moved = RemoteWhisperModel::pinned(
            "ggml-base.bin",
            "ef".repeat(20),
            bytes.len() as u64,
            "ed68e1b9289be4deda8384e06007e492ff725196fba29d1c78ea3280bfa9690c",
        )
        .expect("moved again");
        let WhisperDownloadRunResult::Succeeded(reinstalled) =
            run_to_end(&coordinator, &moved, &source).await
        else {
            panic!("expected a reinstall");
        };
        assert!(!reinstalled.replayed);
        assert_eq!(reinstalled.manifest.source_revision, moved.source_revision);
        assert_eq!(
            std::fs::read(&reinstalled.manifest.model.path).expect("reinstalled bytes"),
            bytes
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
