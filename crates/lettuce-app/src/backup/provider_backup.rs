use std::fmt;

use lettuce_conversations::{
    ArtifactTransferError, ConversationArtifactTransferPort, TrustedArtifactDescriptor,
    TrustedArtifactSink,
};
use lettuce_settings::{SecretPurpose, SecretState, SecretStore};
use lettuce_transfer::{
    BACKUP_MEDIA_SECTION_SCHEMA, BackupConversationArtifact, BackupEnvelopeError, BackupWriter,
    MAX_BACKUP_ENTRIES, ProviderBackupGraphError, ProviderBackupSecret, ProviderBackupSecretOwner,
    ProviderBackupSecretSet, ProviderBackupSource, ProviderBackupSourceError,
    backup_media_section_name, plan_provider_backup_export, provider_backup_secret_owner,
    provider_backup_secret_requirements, verify_backup_artifact, verify_backup_media,
};
use lettuce_types::{ContentHash, TimestampMillis};
use zeroize::Zeroizing;

pub trait BackupMediaReader: Send + Sync {
    fn read_backup_chunk(
        &self,
        hash: &ContentHash,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, lettuce_media::MediaStoreError>;
}

impl<BR, AR> BackupMediaReader for lettuce_media::LocalSyncMediaStore<BR, AR>
where
    BR: lettuce_media::MediaBlobRepository,
    AR: lettuce_media::MediaAssetRepository,
{
    fn read_backup_chunk(
        &self,
        hash: &ContentHash,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, lettuce_media::MediaStoreError> {
        self.read_sync_chunk(hash, offset, max_bytes)
    }
}

/// A finished backup and the account secrets it could not include because
/// the secret store no longer holds their values. Those accounts restore
/// without the value and need it entered again. `missing_files` counts the
/// image and audio files that were already gone.
#[derive(Debug, PartialEq, Eq)]
pub struct ProviderBackupExport<W> {
    pub output: W,
    pub missing_secrets: Vec<ProviderBackupMissingSecret>,
    pub missing_files: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderBackupMissingSecret {
    pub owner: ProviderBackupSecretOwner,
    pub purpose: SecretPurpose,
}

pub struct ProviderBackupCoordinator<'a, R: ?Sized, S: ?Sized, M: ?Sized, A: ?Sized> {
    source: &'a R,
    secrets: &'a S,
    media: &'a M,
    artifacts: &'a A,
}

impl<R: ?Sized, S: ?Sized, M: ?Sized, A: ?Sized> fmt::Debug
    for ProviderBackupCoordinator<'_, R, S, M, A>
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderBackupCoordinator")
            .finish_non_exhaustive()
    }
}

impl<'a, R, S, M, A> ProviderBackupCoordinator<'a, R, S, M, A>
where
    R: ProviderBackupSource + ?Sized,
    S: SecretStore + ?Sized,
    M: BackupMediaReader + ?Sized,
    A: ConversationArtifactTransferPort + ?Sized,
{
    #[must_use]
    pub const fn new(source: &'a R, secrets: &'a S, media: &'a M, artifacts: &'a A) -> Self {
        Self {
            source,
            secrets,
            media,
            artifacts,
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn export(
        &self,
        app_version: impl Into<String>,
        created_at: TimestampMillis,
        password: &str,
    ) -> Result<ProviderBackupExport<Vec<u8>>, ProviderBackupError> {
        self.export_to(Vec::new(), app_version, created_at, password)
            .await
    }

    /// Writes the backup to `out` one section at a time: the data sections,
    /// then each media blob and conversation artifact read, checked and
    /// appended before the next is loaded. On error `out` holds an
    /// incomplete backup and must be discarded. An account secret the store
    /// reports missing is left out and named in the result instead of failing
    /// the backup; the Hugging Face and CivitAI tokens are included when set.
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn export_to<W: std::io::Write>(
        &self,
        out: W,
        app_version: impl Into<String>,
        created_at: TimestampMillis,
        password: &str,
    ) -> Result<ProviderBackupExport<W>, ProviderBackupError> {
        self.export_to_controlled(out, app_version, created_at, password, &|| Ok(()))
            .await
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn export_to_controlled<W: std::io::Write>(
        &self,
        out: W,
        app_version: impl Into<String>,
        created_at: TimestampMillis,
        password: &str,
        check: &(dyn Fn() -> Result<(), ProviderBackupError> + Send + Sync),
    ) -> Result<ProviderBackupExport<W>, ProviderBackupError> {
        check()?;
        let (mut graph, _media_pin) = lettuce_media::pin_media_objects(|| {
            let graph = self.source.read_provider_backup_graph()?;
            let hashes = graph
                .authored
                .media_blobs
                .iter()
                .map(|blob| blob.content_hash.clone())
                .collect();
            Ok::<_, ProviderBackupError>((graph, hashes))
        })
        .inspect_err(|error| {
            tracing::warn!(?error, "backup export: reading the backup graph failed")
        })?;
        self.mark_lost_media(&mut graph);
        let missing_files = lost_files_in_use(&graph);
        tracing::info!("backup export: graph read");
        let requirements = provider_backup_secret_requirements(&graph).inspect_err(|error| {
            tracing::warn!(?error, "backup export: listing the required secrets failed")
        })?;
        let mut secret_set = ProviderBackupSecretSet::default();
        let mut missing_secrets = Vec::new();
        for (reference, purpose) in requirements {
            let before = self
                .secrets
                .status(&reference, &purpose)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        ?error,
                        ?purpose,
                        "backup export: an account secret status could not be read"
                    )
                })?;
            if before.reference != reference || before.purpose != purpose {
                tracing::warn!(
                    ?purpose,
                    "backup export: the secret store answered for a different secret"
                );
                return Err(ProviderBackupError::SecretChanged);
            }
            if before.state == SecretState::Missing {
                let owner = provider_backup_secret_owner(&graph, reference).ok_or(
                    ProviderBackupGraphError::InvalidGraph {
                        reason: "secret owner is missing from the provider backup graph",
                    },
                )?;
                missing_secrets.push(ProviderBackupMissingSecret { owner, purpose });
                secret_set.missing.push(reference);
                continue;
            }
            secret_set
                .secrets
                .push(
                    self.read_present_secret(before)
                        .await
                        .inspect_err(|error| {
                            tracing::warn!(
                                ?error,
                                ?purpose,
                                "backup export: an account secret could not be read"
                            )
                        })?,
                );
        }
        for purpose in [
            SecretPurpose::HuggingFaceAccessToken,
            SecretPurpose::CivitaiAccessToken,
        ] {
            let Some(reference) = purpose.app_secret_ref() else {
                continue;
            };
            let before = self
                .secrets
                .status(&reference, &purpose)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        ?error,
                        ?purpose,
                        "backup export: an app secret status could not be read"
                    )
                })?;
            if before.state != SecretState::Present || before.generation == 0 {
                continue;
            }
            secret_set.app.push(
                self.read_present_secret(before)
                    .await
                    .inspect_err(|error| {
                        tracing::warn!(
                            ?error,
                            ?purpose,
                            "backup export: an app secret could not be read"
                        )
                    })?,
            );
        }
        if !missing_secrets.is_empty() {
            tracing::warn!(
                count = missing_secrets.len(),
                "backup leaves out account secrets the store no longer holds"
            );
        }
        let plan = plan_provider_backup_export(graph, secret_set).inspect_err(|error| {
            tracing::warn!(?error, "backup export: the backup graph failed validation")
        })?;
        tracing::info!(
            sections = plan.data_sections.len(),
            media = plan.media.len(),
            artifacts = plan.artifacts.len(),
            missing_secrets = missing_secrets.len(),
            "backup export: plan ready"
        );
        if plan
            .media
            .len()
            .checked_add(plan.artifacts.len())
            .and_then(|count| count.checked_add(plan.data_sections.len()))
            .is_none_or(|count| count > MAX_BACKUP_ENTRIES)
        {
            return Err(ProviderBackupGraphError::LimitExceeded {
                reason: "backup has more entries than the limit",
            }
            .into());
        }
        let mut writer =
            BackupWriter::new(out, app_version, created_at, password).inspect_err(|error| {
                tracing::warn!(
                    ?error,
                    "backup export: the encrypted writer could not start"
                )
            })?;
        for section in plan.data_sections {
            check()?;
            writer.append_bytes(&section.name, &section.schema, &section.bytes).inspect_err(|error| tracing::warn!(?error, section = %section.name, "backup export: a data section could not be written"))?;
        }
        tracing::info!("backup export: data sections written");
        for (content_hash, byte_size) in &plan.media {
            check()?;
            let bytes = self.read_media(content_hash, *byte_size).inspect_err(|error| tracing::warn!(?error, %content_hash, byte_size, "backup export: a media file could not be read"))?;
            verify_backup_media(content_hash, *byte_size, &bytes).inspect_err(|error| tracing::warn!(?error, %content_hash, byte_size, "backup export: a media file failed its check"))?;
            writer.append_bytes(
                &backup_media_section_name(content_hash),
                BACKUP_MEDIA_SECTION_SCHEMA,
                &bytes,
            ).inspect_err(|error| tracing::warn!(?error, %content_hash, "backup export: a media file could not be written"))?;
        }
        tracing::info!("backup export: media written");
        for descriptor in &plan.artifacts {
            check()?;
            let mut sink = BackupArtifactSink::new(descriptor.clone());
            match descriptor {
                TrustedArtifactDescriptor::Snapshot(reference) => self
                    .artifacts
                    .export_snapshot(reference.artifact_id, &mut sink).inspect_err(|error| tracing::warn!(?error, artifact = %reference.artifact_id, "backup export: a conversation snapshot could not be read"))?,
                TrustedArtifactDescriptor::Replay(reference) => self
                    .artifacts
                    .export_replay(reference.artifact_id, &mut sink).inspect_err(|error| tracing::warn!(?error, artifact = %reference.artifact_id, "backup export: a conversation replay could not be read"))?,
            }
            let artifact = sink.complete().inspect_err(|error| {
                tracing::warn!(
                    ?error,
                    ?descriptor,
                    "backup export: a conversation artifact was incomplete"
                )
            })?;
            let (name, schema) =
                verify_backup_artifact(descriptor, &artifact.bytes).inspect_err(|error| {
                    tracing::warn!(
                        ?error,
                        ?descriptor,
                        "backup export: a conversation artifact failed its check"
                    )
                })?;
            writer
                .append_bytes(&name, &schema, &artifact.bytes)
                .inspect_err(|error| {
                    tracing::warn!(
                        ?error,
                        ?descriptor,
                        "backup export: a conversation artifact could not be written"
                    )
                })?;
        }
        tracing::info!("backup export: artifacts written");
        check()?;
        Ok(ProviderBackupExport {
            output: writer.finish().inspect_err(|error| {
                tracing::warn!(
                    ?error,
                    "backup export: the encrypted writer could not finish"
                )
            })?,
            missing_secrets,
            missing_files,
        })
    }

    /// A media file that is gone or cut short is backed up as missing, as its
    /// record already allows, instead of stopping the backup.
    fn mark_lost_media(&self, graph: &mut lettuce_transfer::ProviderBackupGraph) {
        let mut lost = std::collections::BTreeSet::new();
        for blob in &mut graph.authored.media_blobs {
            if blob.state != lettuce_media::BlobState::Ready {
                continue;
            }
            let last = self.media.read_backup_chunk(
                &blob.content_hash,
                blob.byte_size.saturating_sub(1),
                1,
            );
            if matches!(
                last,
                Err(lettuce_media::MediaStoreError::ObjectMissing
                    | lettuce_media::MediaStoreError::InputRead { .. })
            ) {
                tracing::warn!(content_hash = %blob.content_hash, "backup export: a media file is missing");
                blob.state = lettuce_media::BlobState::Missing;
                lost.insert(blob.content_hash.clone());
            }
        }
        let learning = &mut graph.asr_learning;
        learning
            .audio_assets
            .retain(|audio| !lost.contains(&audio.content_hash));
        let kept = learning
            .audio_assets
            .iter()
            .map(|audio| audio.asset_id)
            .collect::<std::collections::BTreeSet<_>>();
        learning
            .voice_examples
            .retain(|example| kept.contains(&example.audio_asset_id));
    }

    async fn read_present_secret(
        &self,
        before: lettuce_settings::SecretStatus,
    ) -> Result<ProviderBackupSecret, ProviderBackupError> {
        if before.state != SecretState::Present || before.generation == 0 {
            return Err(ProviderBackupError::SecretChanged);
        }
        let value = self
            .secrets
            .load(&before.reference, &before.purpose)
            .await?;
        let after = self
            .secrets
            .status(&before.reference, &before.purpose)
            .await?;
        if after != before {
            return Err(ProviderBackupError::SecretChanged);
        }
        Ok(ProviderBackupSecret {
            reference: before.reference,
            purpose: before.purpose,
            generation: before.generation,
            value,
        })
    }

    fn read_media(
        &self,
        content_hash: &ContentHash,
        byte_size: u64,
    ) -> Result<Zeroizing<Vec<u8>>, ProviderBackupError> {
        let capacity = usize::try_from(byte_size).map_err(|_| {
            ProviderBackupError::Graph(ProviderBackupGraphError::LimitExceeded {
                reason: "media size does not fit in usize",
            })
        })?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(capacity));
        while bytes.len() < capacity {
            let chunk = self.media.read_backup_chunk(
                content_hash,
                u64::try_from(bytes.len()).map_err(|_| {
                    ProviderBackupError::Graph(ProviderBackupGraphError::LimitExceeded {
                        reason: "media read offset does not fit in u64",
                    })
                })?,
                lettuce_media::MAX_SYNC_MEDIA_CHUNK_BYTES.min(capacity - bytes.len()),
            )?;
            if chunk.is_empty() {
                return Err(ProviderBackupError::MediaIncomplete);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

struct BackupArtifactSink {
    expected: TrustedArtifactDescriptor,
    began: bool,
    finished: bool,
    bytes: Zeroizing<Vec<u8>>,
}

impl BackupArtifactSink {
    fn new(expected: TrustedArtifactDescriptor) -> Self {
        Self {
            expected,
            began: false,
            finished: false,
            bytes: Zeroizing::new(Vec::new()),
        }
    }

    fn complete(self) -> Result<BackupConversationArtifact, ArtifactTransferError> {
        if !self.finished {
            return Err(ArtifactTransferError::SinkRejected {
                reason: "artifact was not fully received",
            });
        }
        Ok(BackupConversationArtifact {
            descriptor: self.expected,
            bytes: self.bytes,
        })
    }

    fn expected_size(&self) -> Result<usize, ArtifactTransferError> {
        let size = match &self.expected {
            TrustedArtifactDescriptor::Snapshot(reference) => reference.byte_size,
            TrustedArtifactDescriptor::Replay(reference) => reference.byte_size,
        };
        usize::try_from(size).map_err(|_| ArtifactTransferError::SinkRejected {
            reason: "artifact size does not fit in usize",
        })
    }
}

impl TrustedArtifactSink for BackupArtifactSink {
    fn begin(
        &mut self,
        descriptor: &TrustedArtifactDescriptor,
    ) -> Result<(), ArtifactTransferError> {
        if self.began || descriptor != &self.expected {
            return Err(ArtifactTransferError::SinkRejected {
                reason: "artifact began twice or differs from the expected descriptor",
            });
        }
        self.began = true;
        Ok(())
    }

    fn chunk(&mut self, bytes: &[u8]) -> Result<(), ArtifactTransferError> {
        let expected_size = self.expected_size()?;
        if !self.began
            || self.finished
            || self
                .bytes
                .len()
                .checked_add(bytes.len())
                .is_none_or(|size| size > expected_size)
        {
            return Err(ArtifactTransferError::SinkRejected {
                reason: "chunk exceeds the expected artifact size",
            });
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ArtifactTransferError> {
        let expected_digest = match &self.expected {
            TrustedArtifactDescriptor::Snapshot(reference) => &reference.digest,
            TrustedArtifactDescriptor::Replay(reference) => &reference.digest,
        };
        if !self.began
            || self.finished
            || self.bytes.len() != self.expected_size()?
            || ContentHash::parse(blake3::hash(&self.bytes).to_hex().to_string()).as_ref()
                != Ok(expected_digest)
        {
            return Err(ArtifactTransferError::SinkRejected {
                reason: "artifact is incomplete, finished twice or fails its digest check",
            });
        }
        self.finished = true;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderBackupError {
    #[error("backup export was cancelled")]
    Cancelled,
    #[error("provider backup source failed: {0}")]
    Source(#[from] ProviderBackupSourceError),
    #[error("provider backup graph failed validation: {0}")]
    Graph(#[from] ProviderBackupGraphError),
    #[error("provider backup secret could not be read: {0}")]
    Secret(#[from] lettuce_settings::SecretStoreError),
    #[error("provider backup secret changed while it was being read")]
    SecretChanged,
    #[error("provider backup encryption failed: {0}")]
    Envelope(#[from] BackupEnvelopeError),
    #[error("backup media could not be read: {0}")]
    Media(#[from] lettuce_media::MediaStoreError),
    #[error("backup media ended before its declared size")]
    MediaIncomplete,
    #[error("protected conversation artifact export failed: {0}")]
    Artifact(#[from] ArtifactTransferError),
}

/// A file nothing uses any more is marked missing when it is cleaned up, so
/// only the ones an asset still names count.
fn lost_files_in_use(graph: &lettuce_transfer::ProviderBackupGraph) -> u32 {
    let used = graph
        .authored
        .media_assets
        .iter()
        .map(|asset| asset.blob_id)
        .collect::<std::collections::BTreeSet<_>>();
    let lost = graph.authored.media_blobs.iter().filter(|blob| {
        blob.state == lettuce_media::BlobState::Missing
            && !lettuce_media::is_removed_image(&blob.content_hash)
            && used.contains(&blob.id)
    });
    u32::try_from(lost.count()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use lettuce_characters::{
        Character, CharacterDefaults, CharacterMedia, CharacterPresentationV1, CharacterProfile,
        CharacterProvenance, CharacterRepository, ConversationStarter, CreateCharacterPlan,
        CreateGroupPlan, GroupMember, GroupProfile, GroupRepository, InteractionMode, Persona,
        PersonaRepository, SpeakerSelection, StarterMessage, StarterRole,
    };
    use lettuce_companions::{
        CompanionConversationFinalizer, CompanionConversationSender, CompanionStateOwner,
        CompanionStateReplacement, CompanionStateRepository, CompanionTurnEffectRepository,
        CompanionTurnEffectSeed, EffectActor, PreparedCompanionReply, PreparedCompanionSend,
    };
    use lettuce_context::{
        DetectionPolicy, LorebookBehaviorVersion, LorebookMetadataDraft, LorebookRepository,
    };
    use lettuce_conversations::{
        ConversationKind, ConversationOutboxEvent, ConversationReader, ConversationRepository,
        FinalizationDraft, GenerationCheckpointEnvelope, GenerationCheckpointEvent,
        GenerationFailureCode, GenerationInput, GenerationTurnStatus, MessageDraft, MessagePart,
        MessageRole, MessageVisibility, OperationToken, OutputPolicy, ResolvedInferenceProfile,
        SafetyContext, SendConversation, SnapshotSelection, ToolExecution, ToolExecutionRepository,
        ToolExecutionStatus, ToolOutput, ToolPolicy, UsageCounters, UsageOutcome, UsageRecord,
        UsageUnavailableReason,
    };
    use lettuce_database::Database;
    use lettuce_embeddings::{
        EmbeddingDimensions, EmbeddingVector, MemoryEmbeddingProjection, MemoryEmbeddingRepair,
        MemoryEmbeddingRepository,
    };
    use lettuce_jobs::{
        JobKind, JobMutation, JobSpec, JobStore, JobSubject, OutcomeRef, ProgressSnapshot,
        ResourceAvailability, ResourceClass, SubjectKind, UnitsProgress, WorkerId,
    };
    use lettuce_media::{
        AssetKind, AssetOrigin, AssetProvenanceV1, IngestRequest, LocalMediaBlobStore,
        LocalSyncMediaStore, RetentionClass,
    };
    use lettuce_memory::{
        DynamicMemoryApprovalRepository, DynamicMemoryAttemptStatus, DynamicMemoryRunRepository,
        DynamicMemorySourceMessage, DynamicMemoryStructuredFallbackFormat,
        DynamicMemorySuffixRewind, DynamicMemorySuffixRewindRepository, DynamicMemorySummaryWindow,
        MemoryCategory, MemoryChangeSet, MemoryItem, MemoryRepository, MemoryRetrievalAccess,
        MemoryRetrievalRepository, MemorySummary, MemorySummaryChange, MemorySummaryRepository,
        NewDynamicMemoryInferenceRound, NewDynamicMemoryRunAttempt, Score,
    };
    use lettuce_models::{
        ModelKind, ModelProfile, ModelProfileConfig, ModelProfileRepository, ProviderAccount,
        ProviderAccountRepository, ProviderConfig, ProviderProtocol,
    };
    use lettuce_platform::{DirectorySnapshot, FilesystemAuthority, ManagedRoot};
    use lettuce_settings::{
        InMemorySecretStore, SecretBackendError, SecretOwnerId, SecretPurpose, SecretRecord,
        SecretRef, SecretStatus, SecretStore, SecretStoreError, SecretValue,
    };
    use lettuce_speech::{
        AsrCorrectionRule, AsrIgnoredSuggestion, AsrLearningRepository, AsrVocabularyTerm,
        AsrVoiceExample, AudioProvider, AudioProviderConfig, TtsConfigurationRepository, UserVoice,
    };
    use lettuce_transfer::{
        AsrLearningDocument, BackupEnvelopeError, ConversationHistoryBackup,
        ConversationHistoryBackupError, JobBackup, open_backup,
    };
    use lettuce_types::{
        AudioProviderId, CharacterId, DynamicMemoryAttemptId, DynamicMemoryRunId, GroupId,
        MemoryId, MessageId, ModelProfileId, OperationId, PersonaId, ProviderAccountId, Revision,
        StarterMessageId, ToolExecutionId, UsageEventId, VoiceProfileId,
    };
    use lettuce_usage::{
        JobInferenceUsage, JobInferenceUsageResult, JobUsageLedger, ModelPricing,
        OpenRouterCostInput, UsageCostBasis, UsageCostLedger, UsageLedger,
    };

    use super::*;
    use crate::{
        AppBackend, DIRECT_LAUNCH_REQUEST_FORMAT_V1, DirectConversationLaunchRequest,
        DirectUserParticipant, GROUP_LAUNCH_REQUEST_FORMAT_V1, GroupConversationLaunchRequest,
        LaunchSelection,
    };

    struct ChangingSecretStore {
        status_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SecretStore for ChangingSecretStore {
        async fn put(
            &self,
            _: SecretRecord,
            _: SecretValue,
            _: Option<u64>,
        ) -> Result<SecretStatus, SecretStoreError> {
            Err(SecretStoreError::Backend(SecretBackendError::Unavailable {
                reason: "simulated failure",
            }))
        }

        async fn load(
            &self,
            reference: &SecretRef,
            purpose: &SecretPurpose,
        ) -> Result<SecretValue, SecretStoreError> {
            let _ = (reference, purpose);
            SecretValue::new("changing-secret").map_err(|_| {
                SecretStoreError::Backend(SecretBackendError::Corrupt {
                    reason: "simulated failure",
                })
            })
        }

        async fn status(
            &self,
            reference: &SecretRef,
            purpose: &SecretPurpose,
        ) -> Result<SecretStatus, SecretStoreError> {
            Ok(SecretStatus {
                reference: *reference,
                purpose: purpose.clone(),
                generation: if self.status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    1
                } else {
                    2
                },
                state: SecretState::Present,
                set_at: None,
            })
        }

        async fn delete(
            &self,
            _: &SecretRef,
            _: &SecretPurpose,
            _: Option<u64>,
        ) -> Result<SecretStatus, SecretStoreError> {
            Err(SecretStoreError::Backend(SecretBackendError::Unavailable {
                reason: "simulated failure",
            }))
        }
    }

    #[tokio::test]
    async fn file_backed_full_profile_backup_seals_secrets_and_shared_media() {
        let root = std::env::temp_dir().join(format!("provider-backup-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("backup fixture root");
        let path = root.join("state.sqlite3");
        let secret_store = Arc::new(InMemorySecretStore::new());
        let reference = SecretRef::new();
        let owner = SecretOwnerId::new();
        let purpose = SecretPurpose::ProviderApiKey { owner };
        let provider_account_id = ProviderAccountId::new();
        let backend = AppBackend::open(&path, TimestampMillis::new(1)).expect("open backend");
        ProviderAccountRepository::upsert(
            backend.database(),
            ProviderAccount {
                id: provider_account_id,
                secret_owner_id: owner,
                provider_kind: "openai".into(),
                protocol: ProviderProtocol::OpenAiCompatible,
                label: "Primary".into(),
                endpoint: None,
                enabled: true,
                streaming_enabled: true,
                allow_invalid_tls: false,
                api_key_ref: Some(reference),
                secret_headers: Vec::new(),
                config: ProviderConfig::Standard,
                revision: Revision::new(1),
                created_at: TimestampMillis::new(2),
                updated_at: TimestampMillis::new(2),
            },
            None,
        )
        .expect("store provider");
        let backup_model = ModelProfileRepository::upsert(
            backend.database(),
            ModelProfile {
                id: ModelProfileId::new(),
                provider_account_id,
                external_model_id: "backup/chat-model".into(),
                display_name: "Backup chat model".into(),
                kind: ModelKind::Chat,
                config: ModelProfileConfig {
                    llama_cpp: Default::default(),
                    stable_diffusion: Default::default(),
                    chat_parameters: Default::default(),
                    feature_parameters: Default::default(),
                    capabilities: lettuce_models::ModelCapabilities {
                        input_modalities: lettuce_models::ModalityCapabilities {
                            text: lettuce_models::CapabilityStatus::Supported,
                            ..Default::default()
                        },
                        output_modalities: lettuce_models::ModalityCapabilities {
                            text: lettuce_models::CapabilityStatus::Supported,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                },
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(2),
                updated_at: TimestampMillis::new(2),
            },
            None,
        )
        .expect("store backup model");
        secret_store
            .put(
                SecretRecord::new(reference, purpose),
                SecretValue::new("provider-backup-canary").expect("secret"),
                None,
            )
            .await
            .expect("store secret");
        let audio_reference = SecretRef::new();
        let audio_owner = SecretOwnerId::new();
        let audio_provider_id = AudioProviderId::new();
        TtsConfigurationRepository::upsert_audio_provider(
            backend.database(),
            AudioProvider {
                id: audio_provider_id,
                secret_owner_id: audio_owner,
                label: "Speech provider".into(),
                api_key_ref: Some(audio_reference),
                config: AudioProviderConfig::OpenAiCompatible {
                    base_url: None,
                    request_path: None,
                },
                revision: Revision::new(1),
                created_at: TimestampMillis::new(2),
                updated_at: TimestampMillis::new(2),
            },
            None,
        )
        .expect("store audio provider");
        TtsConfigurationRepository::upsert_user_voice(
            backend.database(),
            UserVoice {
                id: VoiceProfileId::new(),
                provider_id: audio_provider_id,
                name: "Narrator".into(),
                model_id: "tts-model".into(),
                voice_id: "voice-one".into(),
                prompt: Some("Warm delivery".into()),
                revision: Revision::new(1),
                created_at: TimestampMillis::new(2),
                updated_at: TimestampMillis::new(2),
            },
            None,
        )
        .expect("store user voice");
        secret_store
            .put(
                SecretRecord::new(
                    audio_reference,
                    SecretPurpose::AudioApiKey { owner: audio_owner },
                ),
                SecretValue::new("audio-backup-canary").expect("secret"),
                None,
            )
            .await
            .expect("store audio secret");
        let persona = PersonaRepository::create(
            backend.database(),
            Persona::new(
                PersonaId::new(),
                "Backup persona".into(),
                "Preserved authored profile".into(),
                TimestampMillis::new(2),
            )
            .expect("persona"),
        )
        .expect("store persona");
        let default = PersonaRepository::get_default_snapshot(backend.database())
            .expect("default snapshot")
            .state;
        PersonaRepository::set_default(
            backend.database(),
            persona.id,
            default.revision,
            TimestampMillis::new(3),
        )
        .expect("set default persona");
        LorebookRepository::create(
            backend.database(),
            LorebookMetadataDraft {
                name: "Backup lorebook".into(),
                detection_policy: DetectionPolicy::RecentMessageWindow,
                icon_asset_id: None,
                behavior_version: LorebookBehaviorVersion::LegacyV1,
            },
            Vec::new(),
            TimestampMillis::new(2),
        )
        .expect("store lorebook");
        let mut direct_starter_id = None;
        let character_ids = ["Ada", "Bea", "Cora"].map(|name| {
            let id = CharacterId::new();
            let starters = if name == "Cora" {
                let starter_id = lettuce_types::ConversationStarterId::new();
                direct_starter_id = Some(starter_id);
                vec![
                    ConversationStarter::new(
                        starter_id,
                        id,
                        "Backup opening".into(),
                        0,
                        vec![
                            StarterMessage {
                                id: StarterMessageId::new(),
                                role: StarterRole::User,
                                content: String::new(),
                            },
                            StarterMessage {
                                id: StarterMessageId::new(),
                                role: StarterRole::Assistant,
                                content: "Welcome back.".into(),
                            },
                        ],
                        TimestampMillis::new(2),
                    )
                    .expect("conversation starter"),
                ]
            } else {
                Vec::new()
            };
            let mut defaults = CharacterDefaults::default();
            if name == "Cora" {
                defaults.interaction_mode = InteractionMode::Companion;
                defaults.memory_policy = lettuce_characters::MemoryPolicy::Dynamic;
                defaults.model_profile_id = Some(backup_model.id);
                defaults.companion_soul = Some(Default::default());
            }
            CharacterRepository::create(
                backend.database(),
                CreateCharacterPlan {
                    character: Character::new(
                        id,
                        CharacterProfile {
                            name: name.into(),
                            nickname: None,
                            description: Some("A member of the backup cast".into()),
                            definition: None,
                            design_description: None,
                            scenario: None,
                        },
                        CharacterProvenance::default(),
                        defaults,
                        CharacterPresentationV1::default(),
                        None,
                        CharacterMedia::default(),
                        TimestampMillis::new(2),
                    )
                    .expect("character"),
                    scenes: Vec::new(),
                    variants: Vec::new(),
                    starters,
                },
            )
            .expect("store character");
            id
        });
        let group_id = GroupId::new();
        let mut group = GroupProfile::new(
            group_id,
            "Backup cast".into(),
            character_ids
                .iter()
                .copied()
                .take(2)
                .enumerate()
                .map(|(ordinal, character_id)| GroupMember {
                    character_id,
                    ordinal: u32::try_from(ordinal).expect("ordinal"),
                    muted: false,
                    model_profile_override: None,
                })
                .collect(),
            TimestampMillis::new(2),
        )
        .expect("group");
        group.speaker_selection = SpeakerSelection::Director;
        group.time_awareness = true;
        group.disable_character_notes = true;
        group.companion_mode = true;
        GroupRepository::create(
            backend.database(),
            CreateGroupPlan {
                group,
                starting_scene: None,
            },
        )
        .expect("store group");
        lettuce_companions::GroupScheduledNoteRepository::upsert_group_note(
            backend.database(),
            lettuce_companions::GroupScheduledNote {
                id: uuid::Uuid::new_v4(),
                group_id,
                visible_to: vec![character_ids[1]],
                label: "Backup".into(),
                content: "Kept across a restore.".into(),
                available_at: TimestampMillis::new(5),
                expires_at: None,
                recurrence: lettuce_companions::ScheduledNoteRecurrence::None,
                recurrence_window_ms: None,
                enabled: true,
                created_at: TimestampMillis::new(5),
                updated_at: TimestampMillis::new(5),
            },
        )
        .expect("store group note");
        let direct_conversation = backend
            .launch_direct_conversation(
                &DirectConversationLaunchRequest {
                    format_version: DIRECT_LAUNCH_REQUEST_FORMAT_V1,
                    title: "Backup direct chat".into(),
                    user: DirectUserParticipant {
                        display_name: "User".into(),
                        authored_description: None,
                    },
                    character_id: character_ids[2],
                    scene: LaunchSelection::Disabled,
                    starter: LaunchSelection::Explicit(
                        direct_starter_id.expect("direct starter id"),
                    ),
                    persona: LaunchSelection::Explicit(persona.id),
                    operation_key: lettuce_jobs::IdempotencyKey::new("backup-direct-chat")
                        .expect("operation key"),
                },
                TimestampMillis::new(3),
            )
            .expect("launch direct conversation")
            .value
            .conversation;
        let companion_owner = CompanionStateOwner {
            conversation_id: direct_conversation.id,
            character_id: character_ids[2],
            persona_id: Some(persona.id),
        };
        let user_participant_id = direct_conversation
            .participants
            .iter()
            .find(|participant| participant.role == lettuce_conversations::ParticipantRole::User)
            .expect("user participant")
            .id;
        let pending_send = ConversationRepository::begin_send(
            backend.database(),
            &SendConversation {
                conversation_id: direct_conversation.id,
                branch_id: direct_conversation.active_branch_id,
                expected_revision: direct_conversation.revision,
                operation: OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new("backup-pending-send")
                        .expect("operation key"),
                    request_digest: ContentHash::parse(
                        blake3::hash(b"backup pending send").to_hex().to_string(),
                    )
                    .expect("request digest"),
                },
                message: MessageDraft {
                    role: MessageRole::User,
                    author_participant_id: Some(user_participant_id),
                    parts: vec![MessagePart::Text {
                        text: "Persist this pending turn.".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
                swap_roles: false,
            },
            TimestampMillis::new(4),
        )
        .expect("begin pending generation")
        .value;
        let attempt_id = pending_send.turn.attempts[0].id;
        let mut turn_revision = pending_send.turn.revision;
        for (sequence, status) in [
            GenerationTurnStatus::Preparing,
            GenerationTurnStatus::ContextPrepared,
            GenerationTurnStatus::Running,
        ]
        .into_iter()
        .enumerate()
        {
            let sequence = u64::try_from(sequence + 1).expect("checkpoint sequence");
            turn_revision = ConversationRepository::append_event(
                backend.database(),
                pending_send.turn.id,
                turn_revision,
                &OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new(format!("backup-stage-{sequence}"))
                        .expect("stage key"),
                    request_digest: ContentHash::parse(
                        blake3::hash(format!("backup stage {sequence}").as_bytes())
                            .to_hex()
                            .to_string(),
                    )
                    .expect("stage digest"),
                },
                GenerationCheckpointEnvelope {
                    turn_id: pending_send.turn.id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence,
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(4 + i64::try_from(sequence).expect("checkpoint time")),
            )
            .expect("append generation stage")
            .value
            .revision;
        }
        let tool = ToolExecution {
            id: ToolExecutionId::new(),
            conversation_id: direct_conversation.id,
            turn_id: pending_send.turn.id,
            attempt_id,
            ordinal: 0,
            definition_name: "create_memory".into(),
            definition_version: 1,
            provider_call_id: Some("backup-call".into()),
            arguments: serde_json::json!({"content": "remember this"}),
            raw_arguments: Some(r#"{"content":"remember this"}"#.into()),
            provider_replay: None,
            status: ToolExecutionStatus::Requested,
            output: None,
            failure: None,
            revision: Revision::INITIAL,
            requested_at: TimestampMillis::new(8),
            started_at: None,
            finished_at: None,
            updated_at: TimestampMillis::new(8),
        };
        let tool = ToolExecutionRepository::append_tool_executions(
            backend.database(),
            0,
            std::slice::from_ref(&tool),
        )
        .expect("append tool")[0]
            .clone();
        let tool = ToolExecutionRepository::transition_tool_execution(
            backend.database(),
            tool.id,
            tool.revision,
            ToolExecutionStatus::Validated,
            None,
            None,
            TimestampMillis::new(9),
        )
        .expect("validate tool");
        let tool = ToolExecutionRepository::transition_tool_execution(
            backend.database(),
            tool.id,
            tool.revision,
            ToolExecutionStatus::Running,
            None,
            None,
            TimestampMillis::new(10),
        )
        .expect("run tool");
        ToolExecutionRepository::transition_tool_execution(
            backend.database(),
            tool.id,
            tool.revision,
            ToolExecutionStatus::Succeeded,
            Some(ToolOutput {
                value: serde_json::json!({"memory_id": "backup-memory"}),
                is_error: false,
            }),
            None,
            TimestampMillis::new(11),
        )
        .expect("settle tool");
        let conversation_revision =
            ConversationReader::get(backend.database(), direct_conversation.id)
                .expect("conversation after send")
                .conversation
                .revision;
        let usage_model_id = ModelProfileId::new();
        let known_usage = UsageLedger::record(
            backend.database(),
            UsageRecord {
                snapshot: Some(lettuce_conversations::UsageRecordSnapshot {
                    character_name: Some("Recorded character".into()),
                    model_name: Some("Recorded model".into()),
                    provider_kind: Some("openrouter".into()),
                    provider_label: Some("Recorded account".into()),
                    operation_kind: Some("send".into()),
                    finish_reason: Some("error".into()),
                    error_message: Some("Recorded failure".into()),
                    memory_tokens: Some(0),
                    provider_response_id: Some("recorded-response-id".into()),
                    ..Default::default()
                }),
                turn_id: pending_send.turn.id,
                attempt_id,
                outcome: UsageOutcome::Failed,
                usage: UsageCounters::Known(lettuce_conversations::InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: Some(3),
                    web_search_requests: Some(0),
                    cached_input_tokens: Some(5),
                    reasoning_tokens: Some(2),
                    input_tokens: 21,
                    output_tokens: 8,
                }),
                model_profile_id: Some(usage_model_id),
                model_revision: Some(Revision::INITIAL),
                provider_account_id: Some(provider_account_id),
                provider_account_revision: Some(Revision::INITIAL),
                recorded_at: TimestampMillis::new(12),
            },
        )
        .expect("record known conversation usage");
        UsageCostLedger::record_cost(
            backend.database(),
            known_usage.id,
            UsageCostBasis {
                model_profile_id: usage_model_id,
                provider_account_id,
                source: "Backup fixture pricing".into(),
                captured_at: TimestampMillis::new(12),
                pricing: ModelPricing {
                    prompt: "0.001".into(),
                    completion: "0.002".into(),
                    request: "0".into(),
                    image: "0".into(),
                    image_output: "0".into(),
                    web_search: "0".into(),
                    internal_reasoning: "0".into(),
                    input_cache_read: "0.0005".into(),
                    input_cache_write: "0.0015".into(),
                },
                input: OpenRouterCostInput {
                    prompt_tokens: 21,
                    completion_tokens: 8,
                    cached_prompt_tokens: 5,
                    cache_write_tokens: 3,
                    reasoning_tokens: 2,
                    web_search_requests: 0,
                    authoritative_total_cost: None,
                },
                openrouter: None,
            },
        )
        .expect("record conversation cost");
        ConversationRepository::fail_generation(
            backend.database(),
            pending_send.turn.id,
            attempt_id,
            conversation_revision,
            turn_revision,
            &OperationToken {
                key: lettuce_jobs::IdempotencyKey::new("backup-fail-generation")
                    .expect("failure key"),
                request_digest: ContentHash::parse(
                    blake3::hash(b"backup fail generation").to_hex().to_string(),
                )
                .expect("failure digest"),
            },
            GenerationFailureCode::Internal,
            known_usage.id,
            TimestampMillis::new(13),
        )
        .expect("fail generation after settled tool");
        let direct_after_failure =
            ConversationReader::get(backend.database(), direct_conversation.id)
                .expect("conversation after first failure")
                .conversation;
        let unavailable_send = ConversationRepository::begin_send(
            backend.database(),
            &SendConversation {
                conversation_id: direct_after_failure.id,
                branch_id: direct_after_failure.active_branch_id,
                expected_revision: direct_after_failure.revision,
                operation: OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new("backup-unavailable-send")
                        .expect("operation key"),
                    request_digest: ContentHash::parse(
                        blake3::hash(b"backup unavailable send")
                            .to_hex()
                            .to_string(),
                    )
                    .expect("request digest"),
                },
                message: MessageDraft {
                    role: MessageRole::User,
                    author_participant_id: Some(user_participant_id),
                    parts: vec![MessagePart::Text {
                        text: "Preserve unavailable usage too.".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
                swap_roles: false,
            },
            TimestampMillis::new(14),
        )
        .expect("begin unavailable generation")
        .value;
        let mut unavailable_turn_revision = unavailable_send.turn.revision;
        for (sequence, status) in [
            GenerationTurnStatus::Preparing,
            GenerationTurnStatus::ContextPrepared,
            GenerationTurnStatus::Running,
        ]
        .into_iter()
        .enumerate()
        {
            let sequence = u64::try_from(sequence + 1).expect("checkpoint sequence");
            unavailable_turn_revision = ConversationRepository::append_event(
                backend.database(),
                unavailable_send.turn.id,
                unavailable_turn_revision,
                &OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new(format!(
                        "backup-unavailable-stage-{sequence}"
                    ))
                    .expect("stage key"),
                    request_digest: ContentHash::parse(
                        blake3::hash(format!("backup unavailable stage {sequence}").as_bytes())
                            .to_hex()
                            .to_string(),
                    )
                    .expect("stage digest"),
                },
                GenerationCheckpointEnvelope {
                    turn_id: unavailable_send.turn.id,
                    attempt_id: unavailable_send.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence,
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(14 + i64::try_from(sequence).expect("checkpoint time")),
            )
            .expect("append unavailable stage")
            .value
            .revision;
        }
        let unavailable_usage = UsageLedger::record(
            backend.database(),
            UsageRecord {
                snapshot: None,
                turn_id: unavailable_send.turn.id,
                attempt_id: unavailable_send.attempt.id,
                outcome: UsageOutcome::Failed,
                usage: UsageCounters::Unavailable(UsageUnavailableReason::TransportFailed),
                model_profile_id: None,
                model_revision: None,
                provider_account_id: None,
                provider_account_revision: None,
                recorded_at: TimestampMillis::new(18),
            },
        )
        .expect("record unavailable conversation usage");
        let unavailable_conversation_revision =
            ConversationReader::get(backend.database(), direct_conversation.id)
                .expect("conversation with unavailable turn")
                .conversation
                .revision;
        ConversationRepository::fail_generation(
            backend.database(),
            unavailable_send.turn.id,
            unavailable_send.attempt.id,
            unavailable_conversation_revision,
            unavailable_turn_revision,
            &OperationToken {
                key: lettuce_jobs::IdempotencyKey::new("backup-unavailable-failure")
                    .expect("failure key"),
                request_digest: ContentHash::parse(
                    blake3::hash(b"backup unavailable failure")
                        .to_hex()
                        .to_string(),
                )
                .expect("failure digest"),
            },
            GenerationFailureCode::ProviderUnavailable,
            unavailable_usage.id,
            TimestampMillis::new(19),
        )
        .expect("fail unavailable generation");
        let direct_after_failures =
            ConversationReader::get(backend.database(), direct_conversation.id)
                .expect("conversation after failures")
                .conversation;
        let current_companion = CompanionStateRepository::get(backend.database(), companion_owner)
            .expect("current companion state")
            .expect("companion state");
        let effect_pre_state = current_companion.state.clone();
        let mut next_companion_state = current_companion.state;
        next_companion_state.active_signals = vec!["backup continuity".into()];
        next_companion_state.relationship_state.interaction_count = 1;
        next_companion_state.relationship_state.last_interaction_at = TimestampMillis::new(4);
        next_companion_state.updated_at = TimestampMillis::new(20);
        // Real checkpoints so the write path logs the user row (the log is the
        // single source of truth; a checkpoint-less seed would log nothing).
        let effect_send_seed = CompanionTurnEffectSeed {
            actor: EffectActor::User,
            pre_state: Some(effect_pre_state),
            post_state: Some(next_companion_state.clone()),
            ..CompanionTurnEffectSeed::default()
        };
        let effect_send = CompanionConversationSender::begin_companion_send(
            backend.database(),
            PreparedCompanionSend::new(
                SendConversation {
                    conversation_id: direct_after_failures.id,
                    branch_id: direct_after_failures.active_branch_id,
                    expected_revision: direct_after_failures.revision,
                    operation: OperationToken {
                        key: lettuce_jobs::IdempotencyKey::new("backup-effect-send")
                            .expect("effect send key"),
                        request_digest: ContentHash::parse(
                            blake3::hash(b"backup effect send").to_hex().to_string(),
                        )
                        .expect("effect send digest"),
                    },
                    message: MessageDraft {
                        role: MessageRole::User,
                        author_participant_id: Some(user_participant_id),
                        parts: vec![MessagePart::Text {
                            text: "Preserve this companion effect.".into(),
                        }],
                        visibility: MessageVisibility::Visible,
                        pinned: false,
                        scene_edited: false,
                    },
                    swap_roles: false,
                },
                companion_owner,
                CompanionStateReplacement {
                    state: next_companion_state,
                    applied_at: TimestampMillis::new(20),
                },
                effect_send_seed,
            )
            .expect("prepare effect send"),
            TimestampMillis::new(20),
        )
        .expect("begin effect send")
        .value;
        let effect_attempt_id = effect_send.attempt.id;
        let effect_user_message_id = match effect_send.turn.input {
            GenerationInput::UserMessage { message_id } => message_id,
            _ => panic!("expected effect user message"),
        };
        let mut effect_turn_revision = effect_send.turn.revision;
        for (sequence, status) in [
            GenerationTurnStatus::Preparing,
            GenerationTurnStatus::ContextPrepared,
            GenerationTurnStatus::Running,
        ]
        .into_iter()
        .enumerate()
        {
            let sequence = u64::try_from(sequence + 1).expect("effect checkpoint sequence");
            effect_turn_revision = ConversationRepository::append_event(
                backend.database(),
                effect_send.turn.id,
                effect_turn_revision,
                &OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new(format!(
                        "backup-effect-stage-{sequence}"
                    ))
                    .expect("effect stage key"),
                    request_digest: ContentHash::parse(
                        blake3::hash(format!("backup effect stage {sequence}").as_bytes())
                            .to_hex()
                            .to_string(),
                    )
                    .expect("effect stage digest"),
                },
                GenerationCheckpointEnvelope {
                    turn_id: effect_send.turn.id,
                    attempt_id: effect_attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence,
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(20 + i64::try_from(sequence).expect("effect stage time")),
            )
            .expect("append effect stage")
            .value
            .revision;
        }
        let effect_usage = UsageLedger::record(
            backend.database(),
            UsageRecord {
                snapshot: None,
                turn_id: effect_send.turn.id,
                attempt_id: effect_attempt_id,
                outcome: UsageOutcome::Succeeded,
                usage: UsageCounters::Known(lettuce_conversations::InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: None,
                    web_search_requests: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    input_tokens: 7,
                    output_tokens: 4,
                }),
                model_profile_id: Some(backup_model.id),
                model_revision: Some(backup_model.revision),
                provider_account_id: Some(provider_account_id),
                provider_account_revision: Some(Revision::INITIAL),
                recorded_at: TimestampMillis::new(24),
            },
        )
        .expect("record effect usage");
        let direct_before_effect =
            ConversationReader::get(backend.database(), direct_conversation.id)
                .expect("conversation before effect finalization")
                .conversation;
        let ConversationKind::Direct(details) = &direct_before_effect.kind else {
            panic!("expected direct conversation");
        };
        let effect_model = match &details.model {
            SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => {
                model.clone()
            }
            SnapshotSelection::Disabled => panic!("expected effect model"),
        };
        // Finalize through the companion path so the reply's effect is written to
        // the log (the single source of truth the memory job reads), as in production.
        let post_send = CompanionStateRepository::get(backend.database(), companion_owner)
            .expect("post-send companion state")
            .expect("companion state");
        let mut reply_state = post_send.state.clone();
        reply_state.updated_at = TimestampMillis::new(25);
        let reply_seed = CompanionTurnEffectSeed {
            actor: EffectActor::Companion,
            pre_state: Some(post_send.state.clone()),
            post_state: Some(reply_state.clone()),
            ..CompanionTurnEffectSeed::default()
        };
        let reply_prepared = PreparedCompanionReply::new(
            companion_owner,
            CompanionStateReplacement {
                state: reply_state,
                applied_at: TimestampMillis::new(25),
            },
            reply_seed,
        )
        .expect("prepare companion reply");
        let effect_finalized = CompanionConversationFinalizer::finalize_companion_generation(
            backend.database(),
            effect_send.turn.id,
            effect_attempt_id,
            direct_before_effect.revision,
            effect_turn_revision,
            &OperationToken {
                key: lettuce_jobs::IdempotencyKey::new("backup-effect-finalize")
                    .expect("effect finalize key"),
                request_digest: ContentHash::parse(
                    blake3::hash(b"backup effect finalize").to_hex().to_string(),
                )
                .expect("effect finalize digest"),
            },
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "This effect will survive the backup.".into(),
                }],
                ordinal: 0,
                model: effect_model,
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            effect_usage.id,
            reply_prepared,
            TimestampMillis::new(25),
        )
        .expect("finalize effect message")
        .value;
        let effect = CompanionTurnEffectRepository::get_for_message(
            backend.database(),
            direct_conversation.id,
            effect_finalized.assistant_message.id,
        )
        .expect("load processing effect")
        .expect("processing effect");
        let memory_space = MemoryRepository::get_for_branch(
            backend.database(),
            direct_conversation.id,
            lettuce_conversations::ConversationReader::get(
                backend.database(),
                direct_conversation.id,
            )
            .expect("conversation branch")
            .conversation
            .active_branch_id,
        )
        .expect("read conversation memory")
        .expect("dynamic memory space");
        let rewind = DynamicMemorySuffixRewindRepository::rewind_dynamic_memory_suffix(
            backend.database(),
            DynamicMemorySuffixRewind {
                operation_id: OperationId::new(),
                conversation_id: direct_conversation.id,
                invalid_run_id: None,
                expected_memory_revision: memory_space.revision,
                invalidated_effect_ids: vec![effect.id],
                at: TimestampMillis::new(27),
            },
        )
        .expect("rewind companion effect");
        assert_eq!(rewind.invalidated_effect_ids, vec![effect.id]);
        let memory_id = MemoryId::new();
        let memory_after_item = MemoryRepository::compare_and_apply(
            backend.database(),
            MemoryChangeSet {
                space_id: memory_space.id,
                expected_revision: rewind.memory.revision,
                items: vec![MemoryItem {
                    id: memory_id,
                    short_id: lettuce_memory::MemoryShortId::derived(memory_id),
                    text: "The user asked to preserve full backup state.".into(),
                    origin: lettuce_memory::MemoryOrigin::Model,
                    category: Some(MemoryCategory::Preference),
                    source_message_id: Some(effect_user_message_id),
                    source_role: Some(MessageRole::User),
                    observed_at: Some(TimestampMillis::new(20)),
                    observed_time_precision: Some("turn".into()),
                    superseded_by: None,
                    superseded_at: None,
                    supersedes: Vec::new(),
                    token_count: Some(9),
                    is_cold: true,
                    is_pinned: false,
                    importance: Score::from_basis_points(4_000).expect("importance"),
                    persistence_importance: Score::from_basis_points(8_000)
                        .expect("persistence importance"),
                    prompt_importance: Score::from_basis_points(6_000).expect("prompt importance"),
                    volatility: Score::LEGACY_VOLATILITY,
                    access_count: 0,
                    created_at: TimestampMillis::new(28),
                    last_accessed_at: TimestampMillis::new(28),
                }],
            },
        )
        .expect("store backup memory");
        let memory_summary = MemorySummaryRepository::compare_and_apply_summary(
            backend.database(),
            MemorySummaryChange {
                expected_revision: memory_after_item.revision,
                summary: MemorySummary {
                    origin: lettuce_memory::MemoryOrigin::Model,
                    branch_id: direct_conversation.active_branch_id,
                    space_id: memory_space.id,
                    text: "The conversation established a backup preference.".into(),
                    token_count: Some(7),
                    window_start: 0,
                    window_end: 2,
                    source_message_ids: vec![effect_user_message_id, effect.assistant_message_id],
                    updated_at: TimestampMillis::new(29),
                },
            },
        )
        .expect("store backup memory summary");
        let memory_access = MemoryRetrievalRepository::apply_retrieval_access(
            backend.database(),
            MemoryRetrievalAccess {
                conversation_id: direct_conversation.id,
                turn_id: effect_send.turn.id,
                attempt_id: effect_attempt_id,
                space_id: memory_space.id,
                expected_revision: memory_summary.memory.revision,
                selected_memory_ids: vec![memory_id],
                accessed_at: TimestampMillis::new(30),
            },
        )
        .expect("record backup memory access");
        let ready_projection = MemoryEmbeddingProjection {
            space_id: memory_space.id,
            memory_id,
            source_text: "The user asked to preserve full backup state.".into(),
            vector: EmbeddingVector {
                source_revision: "backup-embedding-v4".into(),
                values: vec![0.25; 64],
            },
            dimensions: EmbeddingDimensions::D64,
            updated_at: TimestampMillis::new(31),
        };
        MemoryEmbeddingRepository::put_ready(backend.database(), ready_projection.clone())
            .expect("store ready backup projection");
        let repair_projection = MemoryEmbeddingRepair {
            space_id: memory_space.id,
            memory_id,
            source_text: "The user asked to preserve full backup state.".into(),
            source_revision: "backup-embedding-v5".into(),
            dimensions: EmbeddingDimensions::D128,
            updated_at: TimestampMillis::new(32),
        };
        MemoryEmbeddingRepository::mark_repair_needed(
            backend.database(),
            repair_projection.clone(),
        )
        .expect("store repair-needed backup projection");
        let mut edited_memory = MemoryRepository::get(backend.database(), memory_space.id)
            .expect("read memory before projection staleness")
            .expect("memory before projection staleness");
        edited_memory.items[0].text =
            "The user requires a complete backup without data loss.".into();
        let memory_after_projection_edit = MemoryRepository::compare_and_apply(
            backend.database(),
            MemoryChangeSet {
                space_id: memory_space.id,
                expected_revision: edited_memory.revision,
                items: edited_memory.items,
            },
        )
        .expect("make backup projections stale");
        let source = ConversationReader::timeline_page(
            backend.database(),
            direct_conversation.id,
            direct_conversation.active_branch_id,
            &lettuce_types::PageRequest::default(),
        )
        .expect("read dynamic memory source")
        .items
        .into_iter()
        .find(|message| message.message.id == effect_user_message_id)
        .expect("dynamic memory source");
        let model_snapshot = direct_conversation
            .participants
            .iter()
            .find(|participant| {
                participant.role == lettuce_conversations::ParticipantRole::Character
            })
            .and_then(|participant| match &participant.model_selection {
                SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => {
                    Some(model)
                }
                SnapshotSelection::Disabled => None,
            })
            .expect("dynamic memory model snapshot");
        let provider_account =
            ProviderAccountRepository::get(backend.database(), provider_account_id)
                .expect("read provider account")
                .expect("provider account");
        let dynamic_profile = ResolvedInferenceProfile {
            chat_profile: lettuce_models::resolve_chat_profile(
                &model_snapshot.expected_chat_identity(),
                &backup_model,
                &provider_account,
                &lettuce_models::ChatParameterResolutionInput::default(),
                &lettuce_models::ChatRequirements::default(),
            )
            .expect("resolve dynamic memory profile"),
            tool_policy: ToolPolicy::Required,
            output_policy: OutputPolicy::Plain,
            safety_policy: SafetyContext::Standard,
            correlation_id: None,
        };
        let source_messages = vec![DynamicMemorySourceMessage {
            message_id: source.message.id,
            role: source.message.role,
            render_source: source.message.active_render_source,
            effective_time: source.message.effective_time,
        }];
        let terminal_run_id = DynamicMemoryRunId::new();
        let terminal_attempt_id = DynamicMemoryAttemptId::new();
        let terminal_job = JobStore::create_or_get(
            backend.database(),
            JobSpec::new(
                JobKind::MemoryExtraction,
                JobSubject::new(SubjectKind::MemorySpace, memory_space.id.to_string())
                    .expect("memory job subject"),
                OutcomeRef::MemoryRun(memory_id),
            )
            .with_resources(vec![ResourceClass::Cpu]),
        )
        .expect("terminal memory job")
        .job;
        let terminal_admission = DynamicMemoryRunRepository::admit_dynamic_memory_run_attempt(
            backend.database(),
            NewDynamicMemoryRunAttempt {
                run_id: terminal_run_id,
                attempt_id: terminal_attempt_id,
                conversation_id: direct_conversation.id,
                branch_id: direct_conversation.active_branch_id,
                space_id: memory_space.id,
                cycle_start_change: None,
                starting_memory: memory_after_projection_edit.clone(),
                source_messages: source_messages.clone(),
                profile: dynamic_profile.clone(),
                time_awareness_enabled: true,
                supersession_enabled: true,
                group_companion_members: Vec::new(),
                structured_fallback_format: DynamicMemoryStructuredFallbackFormat::Json,
                summary_window: DynamicMemorySummaryWindow {
                    message_interval: 1,
                    start: 0,
                    end: 1,
                },
                tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                    lettuce_memory::DynamicMemoryToolOptions {
                        group: false,
                        supersession_enabled: true,
                        require_source_message_id: true,
                        group_companion: None,
                    },
                    &|key| key.to_owned(),
                ),
                job_id: terminal_job.id,
                job_attempt: None,
                now: TimestampMillis::new(33),
            },
        )
        .expect("admit terminal dynamic memory run");
        let terminal_processing = DynamicMemoryRunRepository::transition_dynamic_memory_attempt(
            backend.database(),
            terminal_attempt_id,
            terminal_admission.attempt.revision,
            DynamicMemoryAttemptStatus::Processing,
            None,
            TimestampMillis::new(34),
        )
        .expect("start terminal dynamic memory run");
        DynamicMemoryRunRepository::admit_dynamic_memory_inference_round(
            backend.database(),
            terminal_run_id,
            terminal_attempt_id,
            0,
            0,
            NewDynamicMemoryInferenceRound {
                ordinal: 0,
                request_context: lettuce_conversations::ProviderNeutralContext {
                    messages: Vec::new(),
                    attributions: Default::default(),
                    budget: Default::default(),
                },
                parts: vec![MessagePart::ReasoningSummary {
                    text: "No additional memory changes were required.".into(),
                }],
                provider_replay: None,
                usage: None,
                finish_reason: lettuce_memory::DynamicMemoryRoundFinishReason::Stop,
                kind: lettuce_memory::DynamicMemoryRoundKind::Manager,
                provider_request_id: Some("backup-memory-request".into()),
                calls: Vec::new(),
                admitted_at: TimestampMillis::new(35),
            },
        )
        .expect("admit terminal dynamic memory round");
        DynamicMemoryRunRepository::transition_dynamic_memory_attempt(
            backend.database(),
            terminal_attempt_id,
            terminal_processing.revision,
            DynamicMemoryAttemptStatus::Succeeded,
            None,
            TimestampMillis::new(36),
        )
        .expect("finish terminal dynamic memory run");
        let pending_run_id = DynamicMemoryRunId::new();
        let pending_attempt_id = DynamicMemoryAttemptId::new();
        let pending_job = JobStore::create_or_get(
            backend.database(),
            JobSpec::new(
                JobKind::MemoryExtraction,
                JobSubject::new(SubjectKind::MemorySpace, memory_space.id.to_string())
                    .expect("pending memory job subject"),
                OutcomeRef::MemoryRun(memory_id),
            )
            .with_resources(vec![ResourceClass::Cpu]),
        )
        .expect("pending memory job")
        .job;
        DynamicMemoryRunRepository::admit_dynamic_memory_run_attempt(
            backend.database(),
            NewDynamicMemoryRunAttempt {
                run_id: pending_run_id,
                attempt_id: pending_attempt_id,
                conversation_id: direct_conversation.id,
                branch_id: direct_conversation.active_branch_id,
                space_id: memory_space.id,
                cycle_start_change: None,
                starting_memory: memory_after_projection_edit.clone(),
                source_messages,
                profile: dynamic_profile,
                time_awareness_enabled: false,
                supersession_enabled: false,
                group_companion_members: Vec::new(),
                structured_fallback_format: DynamicMemoryStructuredFallbackFormat::Xml,
                summary_window: DynamicMemorySummaryWindow {
                    message_interval: 1,
                    start: 0,
                    end: 1,
                },
                tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                    lettuce_memory::DynamicMemoryToolOptions {
                        group: false,
                        supersession_enabled: false,
                        require_source_message_id: false,
                        group_companion: None,
                    },
                    &|key| key.to_owned(),
                ),
                job_id: pending_job.id,
                job_attempt: None,
                now: TimestampMillis::new(37),
            },
        )
        .expect("admit pending dynamic memory run");
        DynamicMemoryApprovalRepository::prompt_dynamic_memory_if_due(
            backend.database(),
            direct_conversation.id,
            direct_conversation.active_branch_id,
            1,
            1,
            TimestampMillis::new(38),
        )
        .expect("admit pending dynamic memory approval")
        .expect("pending dynamic memory approval");
        let group_conversation = backend
            .launch_group_conversation(
                &GroupConversationLaunchRequest {
                    format_version: GROUP_LAUNCH_REQUEST_FORMAT_V1,
                    title: "Backup group chat".into(),
                    user: DirectUserParticipant {
                        display_name: "User".into(),
                        authored_description: None,
                    },
                    group_id,
                    persona: LaunchSelection::Disabled,
                    operation_key: lettuce_jobs::IdempotencyKey::new("backup-group-chat")
                        .expect("operation key"),
                },
                TimestampMillis::new(3),
            )
            .expect("launch group conversation")
            .value
            .conversation;
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
            .expect("filesystem authority");
        let ingest = LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            Database::open(&path).expect("blob database"),
            Database::open(&path).expect("asset database"),
        );
        let mut image_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        image_bytes.extend_from_slice(&13_u32.to_be_bytes());
        image_bytes.extend_from_slice(b"IHDR");
        image_bytes.extend_from_slice(&2_u32.to_be_bytes());
        image_bytes.extend_from_slice(&3_u32.to_be_bytes());
        image_bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        image_bytes.extend_from_slice(b"backup image bytes");
        let avatar = ingest
            .ingest(
                image_bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::AvatarOriginal,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("ingest avatar");
        let illustration = ingest
            .ingest(
                image_bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::Illustration,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("ingest shared illustration");
        assert_eq!(avatar.blob.id, illustration.blob.id);
        let samples = [0_i16, 1, -1, 0];
        let data_size = u32::try_from(samples.len() * 2).expect("WAV data size");
        let mut voice_bytes = Vec::new();
        voice_bytes.extend_from_slice(b"RIFF");
        voice_bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
        voice_bytes.extend_from_slice(b"WAVEfmt ");
        voice_bytes.extend_from_slice(&16_u32.to_le_bytes());
        voice_bytes.extend_from_slice(&1_u16.to_le_bytes());
        voice_bytes.extend_from_slice(&1_u16.to_le_bytes());
        voice_bytes.extend_from_slice(&16_000_u32.to_le_bytes());
        voice_bytes.extend_from_slice(&32_000_u32.to_le_bytes());
        voice_bytes.extend_from_slice(&2_u16.to_le_bytes());
        voice_bytes.extend_from_slice(&16_u16.to_le_bytes());
        voice_bytes.extend_from_slice(b"data");
        voice_bytes.extend_from_slice(&data_size.to_le_bytes());
        for sample in samples {
            voice_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let voice_audio = ingest
            .ingest(
                voice_bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::OtherAudio,
                    AssetOrigin::Upload,
                    RetentionClass::Library,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("ingest voice example");
        let term = backend
            .database()
            .save_vocabulary(
                AsrVocabularyTerm::new(
                    "Lettuce AI",
                    Some("en"),
                    Some("product"),
                    Some("workspace"),
                    80,
                    TimestampMillis::new(2),
                )
                .expect("vocabulary term"),
            )
            .expect("store vocabulary");
        let correction = backend
            .database()
            .save_correction(
                AsrCorrectionRule::new(
                    "lettuce a eye",
                    "Lettuce AI",
                    Some("en"),
                    Some("group-chat"),
                    true,
                    TimestampMillis::new(2),
                )
                .expect("correction"),
            )
            .expect("store correction");
        backend
            .database()
            .save_ignored_suggestion(AsrIgnoredSuggestion {
                id: lettuce_types::AsrIgnoredSuggestionId::new(),
                wrong: "green salad".into(),
                normalized_wrong: "green salad".into(),
                correct: "green solid".into(),
                normalized_correct: "green solid".into(),
                language: Some("en".into()),
                scope: "direct-chat".into(),
                ignored_count: 2,
                last_ignored_at: TimestampMillis::new(2),
                created_at: TimestampMillis::new(2),
                updated_at: TimestampMillis::new(2),
            })
            .expect("store ignored suggestion");
        let mut voice_example = AsrVoiceExample::new(
            voice_audio.asset.id,
            "Lettuce AI",
            Some("lettuce a eye".into()),
            Some("en"),
            Some("voice-profile"),
            TimestampMillis::new(2),
        )
        .expect("voice example");
        voice_example.vocabulary_term_id = Some(term.id);
        voice_example.correction_id = Some(correction.id);
        backend
            .database()
            .save_voice_example(voice_example.clone())
            .expect("store voice example");
        crate::SpeechTranscriptionCoordinator::new(backend.database(), backend.database())
            .admit(lettuce_speech::TranscriptionRequest {
                retain_audio: false,
                id: lettuce_types::RequestId::new(),
                audio_asset_id: Some(voice_audio.asset.id),
                model: lettuce_speech::AsrModelDescriptor::local(
                    lettuce_speech::AsrModelId::new("small.en-q5_1").expect("model id"),
                    lettuce_types::ContentHash::parse("cd".repeat(32)).expect("model hash"),
                    true,
                ),
                options: lettuce_speech::TranscriptionOptions::default(),
                created_at: TimestampMillis::new(2),
            })
            .expect("admit transcription");
        let backup_job = JobStore::create_or_get(
            backend.database(),
            JobSpec::new(
                JobKind::ArtifactInstall,
                JobSubject::new(SubjectKind::ArtifactInstall, avatar.asset.id.to_string())
                    .expect("job subject"),
                OutcomeRef::ArtifactInstallation(avatar.asset.id),
            )
            .with_resources(vec![ResourceClass::Network, ResourceClass::DiskWrite]),
        )
        .expect("create backup job")
        .job;
        let local_database = backend.database();
        local_database
            .record_local_model_job(
                backup_job.id,
                &serde_json::json!({
                    "type": "model_download",
                    "repo": "org/m",
                    "file": "m.gguf",
                    "display_name": "m"
                }),
            )
            .expect("local model detail");
        local_database
            .record_local_model_job_result(
                backup_job.id,
                &serde_json::json!({"type": "model_installed", "model_path": "/models/m.gguf"}),
            )
            .expect("local model result");
        local_database
            .record_local_model_job_failure(
                backup_job.id,
                &serde_json::json!({"type": "ollama_server", "message": "busy"}),
            )
            .expect("local model failure");
        local_database
            .record_local_model_operation("hf_download:op", "digest", backup_job.id)
            .expect("local model operation");
        local_database
            .record_hugging_face_refusal(backup_job.id, "org/gated")
            .expect("refusal");
        let claimed_at = TimestampMillis::new(backup_job.updated_at.get() + 1);
        let claim = JobStore::claim(
            backend.database(),
            backup_job.id,
            WorkerId::new(),
            claimed_at,
            Duration::from_secs(10),
            &ResourceAvailability::all(),
        )
        .expect("claim backup job")
        .expect("eligible backup job");
        JobStore::append_and_transition(
            backend.database(),
            JobMutation::Start {
                claim: claim.claim.clone(),
                at: TimestampMillis::new(claimed_at.get() + 1),
            },
        )
        .expect("start backup job");
        JobStore::append_and_transition(
            backend.database(),
            JobMutation::Progress {
                claim: claim.claim.clone(),
                progress: ProgressSnapshot {
                    units: Some(UnitsProgress::new(2, Some(4)).expect("job progress")),
                    ..ProgressSnapshot::default()
                },
                at: TimestampMillis::new(claimed_at.get() + 2),
            },
        )
        .expect("progress backup job");
        JobStore::append_and_transition(
            backend.database(),
            JobMutation::RetryScheduled {
                claim: claim.claim,
                at: TimestampMillis::new(claimed_at.get() + 3),
            },
        )
        .expect("retry backup job");
        let usage_id = UsageEventId::new();
        backend
            .database()
            .admit_job_usage(JobInferenceUsage {
                snapshot: None,
                id: usage_id,
                job_id: backup_job.id,
                logical_attempt_id: attempt_id,
                model_profile_id: ModelProfileId::new(),
                model_revision: Revision::INITIAL,
                provider_account_id,
                provider_account_revision: Revision::INITIAL,
                admitted_at: TimestampMillis::new(claimed_at.get() + 4),
                result: None,
            })
            .expect("admit job inference evidence");
        backend
            .database()
            .settle_job_usage(
                usage_id,
                JobInferenceUsageResult::Response {
                    snapshot: None,
                    usage: Some(lettuce_conversations::InferenceUsage {
                        image_tokens: None,
                        audio_tokens: None,
                        total_tokens: None,
                        provider_reported_cost: None,
                        cache_write_tokens: Some(3),
                        web_search_requests: Some(0),
                        cached_input_tokens: Some(5),
                        reasoning_tokens: Some(2),
                        input_tokens: 21,
                        output_tokens: 8,
                    }),
                    provider_response_id: Some("backup-provider-response".into()),
                },
            )
            .expect("settle job inference evidence");
        let before_fork = lettuce_conversations::ConversationReader::get(
            backend.database(),
            direct_conversation.id,
        )
        .expect("conversation before fork");
        let child_branch = ConversationRepository::fork_branch(
            backend.database(),
            &lettuce_conversations::ForkBranch {
                conversation_id: direct_conversation.id,
                source_branch_id: direct_conversation.active_branch_id,
                at_message_id: Some(effect_user_message_id),
                expected_revision: before_fork.conversation.revision,
                operation: lettuce_conversations::OperationToken {
                    key: lettuce_jobs::IdempotencyKey::new("backup-child-memory").expect("key"),
                    request_digest: lettuce_types::ContentHash::parse("f3".repeat(32))
                        .expect("digest"),
                },
            },
            TimestampMillis::new(40),
        )
        .expect("fork backup branch")
        .value
        .branch
        .id;
        let child_space =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(backend.database())
                .expect("branch backup graph")
                .memory
                .spaces
                .into_iter()
                .find(|space| space.branch_id == Some(child_branch))
                .expect("seeded child own space")
                .snapshot;
        let child_memory_id = lettuce_types::MemoryId::new();
        let child_memory = MemoryRepository::compare_and_apply(
            backend.database(),
            MemoryChangeSet {
                space_id: child_space.id,
                expected_revision: child_space.revision,
                items: vec![MemoryItem {
                    id: child_memory_id,
                    short_id: lettuce_memory::MemoryShortId::derived(child_memory_id),
                    text: "The child remembers a different preference.".into(),
                    ..memory_after_projection_edit.items[0].clone()
                }],
            },
        )
        .expect("child independent memory");
        DynamicMemoryApprovalRepository::prompt_dynamic_memory_if_due(
            backend.database(),
            direct_conversation.id,
            child_branch,
            2,
            1,
            TimestampMillis::new(41),
        )
        .expect("child approval")
        .expect("pending child approval");
        drop(backend);

        let reopened = AppBackend::open(&path, TimestampMillis::new(3)).expect("reopen backend");
        let (_, settings_revision) =
            lettuce_models::GlobalModelSettingsRepository::global_model_settings(
                reopened.database(),
            )
            .expect("global model settings");
        lettuce_models::GlobalModelSettingsRepository::save_global_model_settings(
            reopened.database(),
            lettuce_models::ModelSettingsLayer {
                chat_parameters: lettuce_models::ChatParameterProfile {
                    temperature: Some(0.42),
                    ..Default::default()
                },
                llama_cpp: lettuce_models::LlamaCppSettings {
                    threads: Some(6),
                    ..Default::default()
                },
                ..Default::default()
            },
            settings_revision,
            TimestampMillis::now().expect("clock"),
        )
        .expect("save global model settings");
        let media = LocalSyncMediaStore::open(
            root.join("platform-v2/media-blobs"),
            Database::open(&path).expect("blob database"),
            Database::open(&path).expect("asset database"),
        )
        .expect("backup media reader");
        let envelope = ProviderBackupCoordinator::new(
            reopened.database(),
            secret_store.as_ref(),
            &media,
            reopened.database(),
        )
        .export("1.0.0", TimestampMillis::new(4), "backup password")
        .await
        .expect("export backup")
        .output;
        assert!(matches!(
            open_backup(&envelope, "wrong password"),
            Err(BackupEnvelopeError::Authentication { .. })
        ));
        let mut restore_plan = lettuce_transfer::decode_provider_backup_restore_plan(
            std::io::Cursor::new(envelope.clone()),
            "backup password",
        )
        .expect("restore plan");
        assert!(
            !restore_plan
                .graph
                .conversation_history
                .conversations
                .is_empty()
        );
        let private_persistent = root.join("private-persistent-v2");
        let location_authority =
            FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
                .expect("filesystem authority");
        let location = crate::AppDatabaseLocation::new(&private_persistent, &location_authority)
            .expect("database location");
        let coordinated_workspace = root.join("coordinated-restore-workspace");
        let media_root = root.join("platform-v2/media-blobs");
        let coordinated = crate::BackupRestoreCoordinator::new(
            &location,
            &coordinated_workspace,
            &media_root,
            secret_store.as_ref(),
        )
        .restore(
            OperationId::new(),
            std::io::Cursor::new(envelope.clone()),
            "backup password",
            TimestampMillis::new(5),
        )
        .await
        .expect("restore backup into a new database");
        assert_eq!(
            location.active_path().expect("active database"),
            coordinated.database_path
        );
        let coordinated_database =
            Database::open(&coordinated.database_path).expect("coordinated database");
        let coordinated_graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            &coordinated_database,
        )
        .expect("coordinated graph");
        let restored_reference = coordinated_graph
            .accounts
            .iter()
            .find(|account| account.id == provider_account_id)
            .and_then(|account| account.api_key_ref)
            .expect("restored api key reference");
        assert_ne!(restored_reference, reference);
        assert!(
            secret_store
                .load(
                    &restored_reference,
                    &SecretPurpose::ProviderApiKey { owner },
                )
                .await
                .expect("restored secret")
                .with(|value| value == "provider-backup-canary")
        );
        restore_plan
            .graph
            .memory
            .synced_cursors
            .push(lettuce_transfer::BackupMemoryCursor {
                conversation_id: direct_conversation.id,
                branch_id: child_branch,
                window_end: 9,
            });
        let restored = Database::open_in_memory().expect("restore target");
        lettuce_transfer::ProviderBackupRestoreWriter::restore_provider_backup_graph(
            &restored,
            &restore_plan.graph,
            &restore_plan.artifacts,
        )
        .expect("restore graph");
        let mut round_trip =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(&restored)
                .expect("read restored graph");
        lettuce_transfer::canonicalize_and_validate(&mut round_trip)
            .expect("canonical restored graph");
        assert_eq!(round_trip.accounts, restore_plan.graph.accounts);
        assert_eq!(round_trip.profiles, restore_plan.graph.profiles);
        assert_eq!(round_trip.prompts, restore_plan.graph.prompts);
        assert_eq!(round_trip.selections, restore_plan.graph.selections);
        assert_eq!(round_trip.settings, restore_plan.graph.settings);
        assert_eq!(
            round_trip
                .settings
                .model_settings
                .chat_parameters
                .temperature,
            Some(0.42)
        );
        assert_eq!(
            round_trip.audio_providers,
            restore_plan.graph.audio_providers
        );
        assert_eq!(round_trip.user_voices, restore_plan.graph.user_voices);
        assert_eq!(round_trip.authored, restore_plan.graph.authored);
        assert_eq!(round_trip.companion_state.group_scheduled_notes.len(), 1);
        assert!(round_trip.authored.groups.iter().any(|details| {
            details.group.time_awareness
                && details.group.disable_character_notes
                && details.group.companion_mode
        }));
        assert_eq!(round_trip.asr_learning, restore_plan.graph.asr_learning);
        assert_eq!(
            round_trip.conversation_history,
            restore_plan.graph.conversation_history
        );
        assert_eq!(
            round_trip.conversation_runtime,
            restore_plan.graph.conversation_runtime
        );
        assert_eq!(
            round_trip.memory.retrieval_accesses,
            restore_plan.graph.memory.retrieval_accesses
        );
        assert_eq!(
            round_trip.conversation_outbox,
            restore_plan.graph.conversation_outbox
        );
        assert_eq!(round_trip.memory, restore_plan.graph.memory);
        assert_eq!(round_trip.creation, restore_plan.graph.creation);
        assert_eq!(round_trip.job_backup, restore_plan.graph.job_backup);
        assert_eq!(round_trip.job_backup.speech_transcriptions.len(), 1);
        assert_eq!(round_trip.job_backup.local_model_jobs.len(), 1);
        assert_eq!(round_trip.job_backup.local_model_operations.len(), 1);
        assert_eq!(round_trip.job_backup.hugging_face_refusals.len(), 1);
        let restored_job = restored
            .local_model_job(backup_job.id)
            .expect("restored local model job")
            .expect("restored detail");
        assert_eq!(restored_job.detail["repo"], "org/m");
        assert_eq!(
            restored_job.result,
            Some(serde_json::json!({"type": "model_installed", "model_path": "/models/m.gguf"}))
        );
        assert_eq!(
            restored
                .local_model_operation("hf_download:op")
                .expect("restored operation")
                .map(|operation| operation.job_id),
            Some(backup_job.id)
        );
        assert_eq!(
            restored
                .hugging_face_refusal(backup_job.id)
                .expect("restored refusal")
                .as_deref(),
            Some("org/gated")
        );
        assert_eq!(
            round_trip.companion_state,
            restore_plan.graph.companion_state
        );
        assert_eq!(round_trip.dynamic_memory, restore_plan.graph.dynamic_memory);
        assert_eq!(
            round_trip.companion_effects,
            restore_plan.graph.companion_effects
        );
        assert_eq!(
            round_trip.memory_projections,
            restore_plan.graph.memory_projections
        );
        // A backup from before the log rows were carried: a turn effect under its own id, no rows.
        let mut pre_log = restore_plan.graph.clone();
        pre_log.companion_effects.version = 3;
        pre_log.companion_effects.message_effects.clear();
        pre_log.companion_effects.effects = vec![lettuce_companions::CompanionTurnEffect {
            id: lettuce_types::CompanionEffectId::new(),
            ..effect.clone()
        }];
        lettuce_transfer::canonicalize_and_validate(&mut pre_log).expect("pre-log graph");
        let rebuilt_target = Database::open_in_memory().expect("pre-log restore target");
        lettuce_transfer::ProviderBackupRestoreWriter::restore_provider_backup_graph(
            &rebuilt_target,
            &pre_log,
            &restore_plan.artifacts,
        )
        .expect("restore pre-log graph");
        let mut rebuilt =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(&rebuilt_target)
                .expect("read rebuilt graph");
        lettuce_transfer::canonicalize_and_validate(&mut rebuilt).expect("canonical rebuilt graph");
        assert_eq!(
            rebuilt.companion_effects.rewinds,
            restore_plan.graph.companion_effects.rewinds
        );
        assert_eq!(rebuilt.companion_state, restore_plan.graph.companion_state);
        assert!(rebuilt.companion_effects.effects.is_empty());
        let rebuilt_row = rebuilt
            .companion_effects
            .message_effects
            .iter()
            .find(|row| {
                row.message_id == effect.assistant_message_id
                    && row.actor == lettuce_companions::EffectActor::Companion
            })
            .expect("the turn effect is rebuilt into a log row");
        assert_eq!(
            rebuilt_row.draft.relationship_delta,
            effect.seed.relationship_delta
        );
        assert_eq!(
            lettuce_transfer::ProviderBackupRestoreWriter::restore_provider_backup_graph(
                &restored,
                &restore_plan.graph,
                &restore_plan.artifacts,
            ),
            Err(lettuce_transfer::ProviderBackupRestoreWriteError::TargetNotEmpty)
        );
        assert_eq!(restore_plan.secrets.len(), 2);
        assert!(
            restore_plan
                .secrets
                .iter()
                .any(|secret| { secret.value.with(|value| value == "provider-backup-canary") })
        );
        assert!(
            restore_plan
                .secrets
                .iter()
                .any(|secret| { secret.value.with(|value| value == "audio-backup-canary") })
        );
        assert!(
            restore_plan
                .media
                .iter()
                .any(|object| object.content_hash == avatar.blob.content_hash)
        );
        assert!(
            restore_plan
                .media
                .iter()
                .any(|object| object.content_hash == voice_audio.blob.content_hash)
        );
        assert!(!restore_plan.artifacts.is_empty());
        let restore_workspace =
            lettuce_transfer::BackupRestoreWorkspace::open(root.join("restore-workspace"))
                .expect("restore workspace");
        let restore_receipt = restore_workspace
            .stage(&restore_plan)
            .expect("stage restore plan");
        assert_eq!(restore_receipt.media.len(), restore_plan.media.len());
        assert_eq!(
            restore_receipt.artifacts.len(),
            restore_plan.artifacts.len()
        );
        assert_eq!(
            restore_workspace
                .stage(&restore_plan)
                .expect("replay restore staging"),
            restore_receipt
        );
        let restore_admission_request = lettuce_transfer::current_backup_restore_admission(
            OperationId::new(),
            &restore_plan,
            &restore_receipt,
            TimestampMillis::new(1_700_000_000_100),
        )
        .expect("restore admission request");
        let mut changed_receipt = restore_receipt.clone();
        changed_receipt.version += 1;
        assert_eq!(
            lettuce_transfer::current_backup_restore_admission(
                OperationId::new(),
                &restore_plan,
                &changed_receipt,
                TimestampMillis::new(1_700_000_000_100),
            ),
            Err(lettuce_transfer::BackupRestoreAdmissionError::InvalidInput)
        );
        assert_eq!(
            restore_admission_request.counts.document_count,
            lettuce_transfer::PROVIDER_BACKUP_FIXED_SECTIONS as u64
        );
        assert_eq!(
            restore_admission_request.source_version,
            lettuce_transfer::BackupRestoreSourceVersion::CurrentV2
        );
        assert_eq!(
            restore_admission_request.counts.media_count,
            restore_plan.media.len() as u64
        );
        assert_eq!(
            restore_admission_request.counts.secret_count,
            restore_plan.secrets.len() as u64
        );
        let restore_admission =
            lettuce_transfer::BackupRestoreAdmissionRepository::admit_backup_restore(
                reopened.database(),
                restore_admission_request.clone(),
            )
            .expect("admit restore");
        assert!(!restore_admission.replayed);
        assert!(
            lettuce_transfer::BackupRestoreAdmissionRepository::admit_backup_restore(
                reopened.database(),
                restore_admission_request,
            )
            .expect("replay restore admission")
            .replayed
        );
        let receipt_bytes = std::fs::read(
            root.join("restore-workspace")
                .join("restore")
                .join("receipt.json"),
        )
        .expect("restore receipt bytes");
        assert!(
            !receipt_bytes
                .windows("provider-backup-canary".len())
                .any(|window| window == b"provider-backup-canary")
        );
        assert!(
            !receipt_bytes
                .windows("audio-backup-canary".len())
                .any(|window| window == b"audio-backup-canary")
        );
        let sections = open_backup(&envelope, "backup password").expect("open backup");
        assert_eq!(sections.len(), 25);
        assert!(
            sections[1]
                .bytes
                .windows("provider-backup-canary".len())
                .any(|window| window == b"provider-backup-canary")
        );
        assert!(
            sections[1]
                .bytes
                .windows("audio-backup-canary".len())
                .any(|window| window == b"audio-backup-canary")
        );
        assert!(
            !sections[0]
                .bytes
                .windows("provider-backup-canary".len())
                .any(|window| window == b"provider-backup-canary")
        );
        assert!(
            !sections[0]
                .bytes
                .windows("audio-backup-canary".len())
                .any(|window| window == b"audio-backup-canary")
        );
        let metadata: serde_json::Value =
            serde_json::from_slice(&sections[0].bytes).expect("metadata JSON");
        let learning: AsrLearningDocument =
            serde_json::from_slice(&sections[2].bytes).expect("ASR learning JSON");
        assert_eq!(learning.vocabulary, vec![term]);
        assert_eq!(learning.corrections, vec![correction]);
        assert_eq!(learning.ignored_suggestions.len(), 1);
        assert_eq!(learning.voice_examples, vec![voice_example]);
        assert_eq!(learning.audio_assets.len(), 1);
        assert_eq!(learning.audio_assets[0].asset_id, voice_audio.asset.id);
        assert_eq!(
            learning.audio_assets[0].content_hash,
            voice_audio.blob.content_hash
        );
        let history: ConversationHistoryBackup =
            serde_json::from_slice(&sections[3].bytes).expect("conversation history JSON");
        assert_eq!(history.conversations.len(), 2);
        let direct = history
            .conversations
            .iter()
            .find(|backup| backup.aggregate.conversation.id == direct_conversation.id)
            .expect("direct conversation backup");
        assert!(matches!(
            &direct.aggregate.conversation.kind,
            ConversationKind::Direct(_)
        ));
        assert_eq!(direct.messages.len(), 6);
        assert_eq!(
            direct.messages[0].revisions[0].parts,
            vec![MessagePart::Text {
                text: String::new()
            }]
        );
        assert_eq!(direct.messages[1].timeline_ordinal, 2);
        let starter_snapshot = match direct.messages[0]
            .initial_origin
            .as_ref()
            .expect("starter origin")
        {
            lettuce_conversations::InitialMessageOrigin::StarterMessage {
                snapshot_ref, ..
            } => snapshot_ref,
            lettuce_conversations::InitialMessageOrigin::SelectedScene { .. } => {
                panic!("starter origin")
            }
        };
        let starter_section = sections
            .iter()
            .find(|section| {
                section.name == format!("conversation/snapshots/{}", starter_snapshot.artifact_id)
            })
            .expect("starter snapshot section");
        assert_eq!(
            starter_section.bytes.len(),
            usize::try_from(starter_snapshot.byte_size).expect("snapshot size")
        );
        assert_eq!(
            ContentHash::parse(blake3::hash(&starter_section.bytes).to_hex().to_string())
                .expect("snapshot hash"),
            starter_snapshot.digest
        );
        assert!(
            starter_section
                .bytes
                .windows("Welcome back.".len())
                .any(|window| window == b"Welcome back.")
        );
        let group = history
            .conversations
            .iter()
            .find(|backup| backup.aggregate.conversation.id == group_conversation.id)
            .expect("group conversation backup");
        assert!(matches!(
            &group.aggregate.conversation.kind,
            ConversationKind::Group(_)
        ));
        assert!(group.messages.is_empty());
        let runtime: lettuce_transfer::ConversationRuntimeBackup =
            serde_json::from_slice(&sections[4].bytes).expect("conversation runtime JSON");
        let jobs: JobBackup = serde_json::from_slice(&sections[5].bytes).expect("jobs JSON");
        let usage: lettuce_transfer::ConversationUsageBackup =
            serde_json::from_slice(&sections[6].bytes).expect("conversation usage JSON");
        let outbox: lettuce_transfer::ConversationOutboxBackup =
            serde_json::from_slice(&sections[7].bytes).expect("conversation outbox JSON");
        let companion: lettuce_transfer::CompanionStateBackup =
            serde_json::from_slice(&sections[8].bytes).expect("companion state JSON");
        let companion_effects: lettuce_transfer::CompanionEffectBackup =
            serde_json::from_slice(&sections[9].bytes).expect("companion effects JSON");
        let group_companion: lettuce_transfer::GroupCompanionBackup =
            serde_json::from_slice(&sections[10].bytes).expect("group companion JSON");
        let memory: lettuce_transfer::MemoryBackup =
            serde_json::from_slice(&sections[11].bytes).expect("memory JSON");
        let memory_projections: lettuce_transfer::MemoryProjectionBackup =
            serde_json::from_slice(&sections[12].bytes).expect("memory projections JSON");
        let dynamic_memory: lettuce_transfer::DynamicMemoryBackup =
            serde_json::from_slice(&sections[13].bytes).expect("dynamic memory JSON");
        assert!(group_companion.checkpoints.is_empty());
        assert_eq!(usage.events.len(), 3);
        let known = usage
            .events
            .iter()
            .find(|entry| entry.event.id == known_usage.id)
            .expect("known usage");
        assert_eq!(known.event, known_usage);
        assert!(known.cost_basis.is_some());
        assert_eq!(known.overlapping_job_inference_ids, vec![usage_id]);
        let unavailable = usage
            .events
            .iter()
            .find(|entry| entry.event.id == unavailable_usage.id)
            .expect("unavailable usage");
        assert!(matches!(
            unavailable.event.record.usage,
            UsageCounters::Unavailable(UsageUnavailableReason::TransportFailed)
        ));
        assert!(unavailable.cost_basis.is_none());
        assert!(unavailable.overlapping_job_inference_ids.is_empty());
        assert_eq!(outbox.conversations.len(), 2);
        let direct_outbox = outbox
            .conversations
            .iter()
            .find(|journal| journal.conversation_id == direct_conversation.id)
            .expect("direct conversation outbox");
        assert!(direct_outbox.operations.len() > direct_outbox.events.len());
        assert_eq!(
            direct_outbox
                .events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            (1..=u64::try_from(direct_outbox.events.len()).expect("outbox length"))
                .collect::<Vec<_>>()
        );
        assert!(direct_outbox.events.iter().any(|event| {
            matches!(
                event.event,
                ConversationOutboxEvent::TurnFailed { usage_event_id, .. }
                    if usage_event_id == unavailable_usage.id
            )
        }));
        let mut corrupt_outbox = outbox.clone();
        corrupt_outbox
            .conversations
            .iter_mut()
            .find(|journal| journal.conversation_id == direct_conversation.id)
            .expect("direct conversation outbox")
            .events[1]
            .sequence = 1;
        assert!(matches!(
            corrupt_outbox.canonicalize_and_validate(&history, &runtime, &usage),
            Err(lettuce_transfer::ConversationOutboxBackupError::InvalidData { .. })
        ));
        // A chat keeps its relationship in its message log; no backup carries a shared one.
        assert!(companion.relationships.is_empty());
        assert_eq!(companion.sessions.len(), 1);
        assert_eq!(companion.episodes.len(), 1);
        assert!(companion.receipts.is_empty());
        assert_eq!(companion.sessions[0].owner, companion_owner);
        assert_eq!(
            companion.sessions[0].active_signals,
            vec!["backup continuity"]
        );
        assert_eq!(companion.episodes[0].episode_index, 1);
        let current_graph =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(reopened.database())
                .expect("current backup graph");
        let mut corrupt_companion = companion.clone();
        corrupt_companion.episodes[0].episode_index = 0;
        assert!(matches!(
            corrupt_companion.canonicalize_and_validate(&current_graph.authored, &history),
            Err(lettuce_transfer::CompanionStateBackupError::InvalidData { .. })
        ));
        // A chat whose persona changed after its start still backs up: only the session follows the change.
        let mut switched_persona = companion.clone();
        switched_persona.sessions[0].owner.persona_id = None;
        switched_persona
            .canonicalize_and_validate(&current_graph.authored, &history)
            .expect("a session on another persona than the launch");
        assert!(companion_effects.effects.is_empty());
        assert_eq!(companion_effects.rewinds.len(), 1);
        assert!(
            companion_effects
                .message_effects
                .iter()
                .any(|row| row.message_id == effect.assistant_message_id)
        );
        assert!(
            companion_effects.rewinds[0]
                .invalidated_effect_ids
                .is_empty()
        );
        assert_eq!(companion_effects.rewinds[0].resulting_memory, rewind.memory);
        let mut corrupt_effects = companion_effects.clone();
        corrupt_effects.effects.push(effect.clone());
        assert!(matches!(
            corrupt_effects.canonicalize_and_validate(&history, &runtime),
            Err(lettuce_transfer::CompanionEffectBackupError::InvalidData { .. })
        ));
        // A launch creates no companion pool: only the three chat spaces travel.
        assert_eq!(memory.spaces.len(), 3);
        assert!(memory.unbound_pools.is_empty());
        let child_backup = memory
            .spaces
            .iter()
            .find(|space| space.branch_id == Some(child_branch))
            .expect("restored child memory");
        assert_eq!(child_backup.snapshot, child_memory);
        let direct_memory = memory
            .spaces
            .iter()
            .find(|space| space.snapshot.id == memory_after_projection_edit.id)
            .expect("direct memory");
        assert!(
            direct_memory.conversation_id == direct_conversation.id
                || direct_memory
                    .shared_conversation_ids
                    .contains(&direct_conversation.id)
        );
        assert_eq!(
            direct_memory.snapshot.revision,
            memory_after_projection_edit.revision
        );
        assert_eq!(direct_memory.snapshot.items.len(), 1);
        assert_eq!(direct_memory.snapshot.items[0].id, memory_id);
        assert_eq!(direct_memory.snapshot.items[0].access_count, 2);
        assert_ne!(
            direct_memory.snapshot.items[0].text,
            ready_projection.source_text
        );
        assert!(!direct_memory.snapshot.items[0].is_cold);
        assert_eq!(
            direct_memory.summary.as_ref().expect("memory summary"),
            &memory_summary.summary
        );
        assert_eq!(memory.retrieval_accesses, vec![memory_access.clone()]);
        let mut corrupt_memory = memory.clone();
        corrupt_memory.retrieval_accesses[0].access.space_id = lettuce_types::MemorySpaceId::new();
        assert!(matches!(
            corrupt_memory.canonicalize_and_validate(&history, &runtime, &companion_effects),
            Err(lettuce_transfer::MemoryBackupError::InvalidData { .. })
        ));
        assert_eq!(memory_projections.projections.len(), 2);
        let ready = memory_projections
            .projections
            .iter()
            .find(|projection| {
                projection.source_revision == ready_projection.vector.source_revision
            })
            .expect("ready projection");
        assert_eq!(ready.space_id, memory_space.id);
        assert_eq!(ready.memory_id, memory_id);
        assert_eq!(ready.dimensions, 64);
        let lettuce_transfer::BackupMemoryProjectionState::Ready { vector_le_hex } = &ready.state
        else {
            panic!("ready projection state");
        };
        assert_eq!(
            vector_le_hex,
            &ready_projection
                .vector
                .values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let repair = memory_projections
            .projections
            .iter()
            .find(|projection| projection.source_revision == repair_projection.source_revision)
            .expect("repair projection");
        assert_eq!(repair.dimensions, 128);
        assert_eq!(
            repair.state,
            lettuce_transfer::BackupMemoryProjectionState::RepairNeeded
        );
        let mut corrupt_projections = memory_projections.clone();
        corrupt_projections.projections[0].space_id = lettuce_types::MemorySpaceId::new();
        assert!(matches!(
            corrupt_projections.canonicalize_and_validate(&memory),
            Err(lettuce_transfer::MemoryProjectionBackupError::InvalidData { .. })
        ));
        assert_eq!(dynamic_memory.runs.len(), 2);
        assert_eq!(dynamic_memory.pending_approvals.len(), 2);
        assert!(
            dynamic_memory
                .pending_approvals
                .iter()
                .any(|approval| approval.branch_id == child_branch && approval.pending)
        );
        let terminal_run = dynamic_memory
            .runs
            .iter()
            .find(|entry| entry.run.id == terminal_run_id)
            .expect("terminal dynamic memory run");
        assert_eq!(terminal_run.attempts.len(), 1);
        assert_eq!(
            terminal_run.attempts[0].attempt.status,
            DynamicMemoryAttemptStatus::Succeeded
        );
        assert_eq!(terminal_run.attempts[0].rounds.len(), 1);
        assert_eq!(
            terminal_run.attempts[0].rounds[0]
                .round
                .provider_request_id
                .as_deref(),
            Some("backup-memory-request")
        );
        let pending_run = dynamic_memory
            .runs
            .iter()
            .find(|entry| entry.run.id == pending_run_id)
            .expect("pending dynamic memory run");
        assert_eq!(
            pending_run.attempts[0].attempt.status,
            DynamicMemoryAttemptStatus::Created
        );
        let mut corrupt_dynamic_memory = dynamic_memory.clone();
        corrupt_dynamic_memory.runs[0].run.space_id = lettuce_types::MemorySpaceId::new();
        assert!(matches!(
            corrupt_dynamic_memory.canonicalize_and_validate(&history, &jobs, &memory),
            Err(lettuce_transfer::DynamicMemoryBackupError::InvalidData { .. })
        ));
        let backed_up_job = jobs
            .jobs
            .iter()
            .find(|job| job.snapshot.id == backup_job.id)
            .expect("backed up job");
        assert_eq!(backed_up_job.snapshot.state, lettuce_jobs::JobState::Queued);
        assert_eq!(backed_up_job.snapshot.attempt.get(), 1);
        assert_eq!(backed_up_job.events.len(), 6);
        assert_eq!(jobs.inference.len(), 1);
        assert_eq!(jobs.inference[0].evidence.id, usage_id);
        assert!(matches!(
            &jobs.inference[0].evidence.result,
            Some(JobInferenceUsageResult::Response {
                provider_response_id: Some(id),
                ..
            }) if id == "backup-provider-response"
        ));
        let mut corrupt_jobs = jobs.clone();
        corrupt_jobs
            .jobs
            .iter_mut()
            .find(|job| job.snapshot.id == backup_job.id)
            .expect("backed up job")
            .events[0]
            .seq = lettuce_jobs::EventSeq::new(2);
        assert!(matches!(
            corrupt_jobs.canonicalize_and_validate(),
            Err(lettuce_transfer::JobBackupError::InvalidData { .. })
        ));
        let direct_runtime = runtime
            .conversations
            .iter()
            .find(|value| value.conversation_id == direct_conversation.id)
            .expect("direct runtime");
        assert_eq!(direct_runtime.turns.len(), 3);
        assert_eq!(direct_runtime.turns[0].turn.id, pending_send.turn.id);
        assert_eq!(direct_runtime.turns[0].turn.attempts.len(), 1);
        assert_eq!(direct_runtime.turns[0].attempts.len(), 1);
        assert_eq!(direct_runtime.turns[0].attempts[0].checkpoints.len(), 3);
        assert_eq!(direct_runtime.turns[0].attempts[0].tools.len(), 1);
        assert_eq!(
            direct_runtime.turns[0].attempts[0].tools[0].status,
            ToolExecutionStatus::Succeeded
        );
        let mut corrupt_runtime = runtime.clone();
        corrupt_runtime
            .conversations
            .iter_mut()
            .find(|value| value.conversation_id == direct_conversation.id)
            .expect("direct runtime")
            .turns[0]
            .attempts[0]
            .attempt_id = lettuce_types::GenerationAttemptId::new();
        assert!(matches!(
            corrupt_runtime.canonicalize_and_validate(&history),
            Err(lettuce_transfer::ConversationRuntimeBackupError::InvalidData { .. })
        ));
        let mut corrupt_history = history.clone();
        corrupt_history
            .conversations
            .iter_mut()
            .find(|backup| backup.aggregate.conversation.id == direct_conversation.id)
            .expect("direct conversation backup")
            .messages[1]
            .message
            .parent_message_id = Some(MessageId::new());
        assert!(matches!(
            corrupt_history.canonicalize_and_validate(&BTreeSet::new()),
            Err(ConversationHistoryBackupError::InvalidData { .. })
        ));
        assert_eq!(metadata["settings"]["value"]["analytics_enabled"], true);
        assert_eq!(metadata["audio_providers"][0]["label"], "Speech provider");
        assert_eq!(metadata["user_voices"][0]["name"], "Narrator");
        assert_eq!(
            metadata["authored"]["personas"][0]["title"],
            "Backup persona"
        );
        assert_eq!(
            metadata["authored"]["persona_default"]["persona_id"],
            persona.id.to_string()
        );
        assert_eq!(
            metadata["authored"]["lorebooks"]
                .as_array()
                .expect("lorebooks array")
                .len(),
            1
        );
        assert_eq!(
            metadata["authored"]["characters"]
                .as_array()
                .expect("characters array")
                .len(),
            3
        );
        assert_eq!(
            metadata["authored"]["groups"][0]["group"]["name"],
            "Backup cast"
        );
        let image_section = sections
            .iter()
            .find(|section| section.name == format!("media/blobs/{}", avatar.blob.content_hash))
            .expect("image section");
        assert_eq!(&*image_section.bytes, &image_bytes);
        let voice_section = sections
            .iter()
            .find(|section| {
                section.name == format!("media/blobs/{}", voice_audio.blob.content_hash)
            })
            .expect("voice section");
        assert_eq!(&*voice_section.bytes, &voice_bytes);
        assert_eq!(
            metadata["authored"]["media_assets"]
                .as_array()
                .expect("assets")
                .len(),
            3
        );
        assert_eq!(
            metadata["authored"]["media_blobs"]
                .as_array()
                .expect("blobs")
                .len(),
            2
        );

        let hash = avatar.blob.content_hash.as_str();
        std::fs::remove_file(
            root.join("platform-v2/media-blobs/objects")
                .join(&hash[..2])
                .join(&hash[2..4])
                .join(hash),
        )
        .expect("remove media fixture");
        let export = reopened
            .provider_backup(secret_store.as_ref(), &media)
            .export("1.0.0", TimestampMillis::new(5), "backup password")
            .await
            .expect("a lost image does not stop the backup");
        assert_eq!(export.missing_files, 1);
        let sections = open_backup(&export.output, "backup password").expect("open backup");
        assert!(
            !sections
                .iter()
                .any(|section| section.name == format!("media/blobs/{hash}"))
        );
        assert!(sections.iter().any(
            |section| section.name == format!("media/blobs/{}", voice_audio.blob.content_hash)
        ));

        let changing = ChangingSecretStore {
            status_calls: AtomicUsize::new(0),
        };
        assert_eq!(
            reopened
                .provider_backup(&changing, &media)
                .export("1.0.0", TimestampMillis::new(6), "backup password")
                .await,
            Err(ProviderBackupError::SecretChanged)
        );
    }

    struct AppTokenFailingStore {
        inner: InMemorySecretStore,
        fail_status: bool,
    }

    #[async_trait::async_trait]
    impl SecretStore for AppTokenFailingStore {
        async fn put(
            &self,
            record: SecretRecord,
            value: SecretValue,
            expected: Option<u64>,
        ) -> Result<SecretStatus, SecretStoreError> {
            if record.purpose.app_secret_ref().is_some() {
                return Err(SecretStoreError::Backend(SecretBackendError::Unavailable {
                    reason: "simulated failure",
                }));
            }
            self.inner.put(record, value, expected).await
        }

        async fn load(
            &self,
            reference: &SecretRef,
            purpose: &SecretPurpose,
        ) -> Result<SecretValue, SecretStoreError> {
            self.inner.load(reference, purpose).await
        }

        async fn status(
            &self,
            reference: &SecretRef,
            purpose: &SecretPurpose,
        ) -> Result<SecretStatus, SecretStoreError> {
            if self.fail_status && purpose.app_secret_ref().is_some() {
                return Err(SecretStoreError::Backend(SecretBackendError::Unavailable {
                    reason: "simulated failure",
                }));
            }
            self.inner.status(reference, purpose).await
        }

        async fn delete(
            &self,
            reference: &SecretRef,
            purpose: &SecretPurpose,
            expected: Option<u64>,
        ) -> Result<SecretStatus, SecretStoreError> {
            self.inner.delete(reference, purpose, expected).await
        }
    }

    #[tokio::test]
    async fn backup_names_accounts_with_missing_keys_and_carries_app_tokens() {
        let root = std::env::temp_dir().join(format!("provider-backup-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("backup fixture root");
        let path = root.join("state.sqlite3");
        let backend = AppBackend::open(&path, TimestampMillis::new(1)).expect("open backend");
        let owner = SecretOwnerId::new();
        let provider_account_id = ProviderAccountId::new();
        ProviderAccountRepository::upsert(
            backend.database(),
            ProviderAccount {
                id: provider_account_id,
                secret_owner_id: owner,
                provider_kind: "openai".into(),
                protocol: ProviderProtocol::OpenAiCompatible,
                label: "Wiped keyring".into(),
                endpoint: None,
                enabled: true,
                streaming_enabled: true,
                allow_invalid_tls: false,
                api_key_ref: Some(SecretRef::new()),
                secret_headers: Vec::new(),
                config: ProviderConfig::Standard,
                revision: Revision::new(1),
                created_at: TimestampMillis::new(2),
                updated_at: TimestampMillis::new(2),
            },
            None,
        )
        .expect("store provider");
        let source_store = InMemorySecretStore::new();
        let hugging_face = SecretPurpose::HuggingFaceAccessToken;
        let hugging_face_ref = hugging_face.app_secret_ref().expect("app secret ref");
        source_store
            .put(
                SecretRecord::new(hugging_face_ref, hugging_face.clone()),
                SecretValue::new("hf-backup-token").expect("secret"),
                None,
            )
            .await
            .expect("store token");
        let media = LocalSyncMediaStore::open(
            root.join("platform-v2/media-blobs"),
            Database::open(&path).expect("blob database"),
            Database::open(&path).expect("asset database"),
        )
        .expect("backup media reader");
        let export = backend
            .provider_backup(&source_store, &media)
            .export("1.0.0", TimestampMillis::new(4), "backup password")
            .await
            .expect("a missing key does not block the backup");
        assert_eq!(
            export.missing_secrets,
            vec![ProviderBackupMissingSecret {
                owner: ProviderBackupSecretOwner::ProviderAccount {
                    id: provider_account_id,
                    label: "Wiped keyring".into(),
                },
                purpose: SecretPurpose::ProviderApiKey { owner },
            }]
        );
        let location_authority =
            FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
                .expect("filesystem authority");
        let location = crate::AppDatabaseLocation::new(
            root.join("private-persistent-v2"),
            &location_authority,
        )
        .expect("database location");
        let target_store = InMemorySecretStore::new();
        let restore_id = OperationId::new();
        let restored = crate::BackupRestoreCoordinator::new(
            &location,
            &root.join("restore-workspace"),
            &root.join("platform-v2/media-blobs"),
            &target_store,
        )
        .restore(
            restore_id,
            std::io::Cursor::new(export.output.clone()),
            "backup password",
            TimestampMillis::new(5),
        )
        .await
        .expect("restore backup");
        assert!(
            target_store
                .load(&hugging_face_ref, &hugging_face)
                .await
                .expect("restored token")
                .with(|value| value == "hf-backup-token")
        );
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            &Database::open(&restored.database_path).expect("restored database"),
        )
        .expect("restored graph");
        let restored_ref = graph.accounts[0].api_key_ref.expect("reference kept");
        assert_eq!(
            target_store
                .status(&restored_ref, &SecretPurpose::ProviderApiKey { owner })
                .await
                .expect("status")
                .state,
            SecretState::Missing
        );

        let local_store = InMemorySecretStore::new();
        local_store
            .put(
                SecretRecord::new(hugging_face_ref, hugging_face.clone()),
                SecretValue::new("hf-device-token").expect("secret"),
                None,
            )
            .await
            .expect("store device token");
        crate::BackupRestoreCoordinator::new(
            &location,
            &root.join("restore-workspace"),
            &root.join("platform-v2/media-blobs"),
            &local_store,
        )
        .restore(
            restore_id,
            std::io::Cursor::new(export.output.clone()),
            "backup password",
            TimestampMillis::new(6),
        )
        .await
        .expect("restore over a device token");
        assert!(
            local_store
                .load(&hugging_face_ref, &hugging_face)
                .await
                .expect("device token")
                .with(|value| value == "hf-device-token")
        );
        for (fail_status, stage) in [
            (false, crate::BackupAppSecretFailureStage::Store),
            (true, crate::BackupAppSecretFailureStage::Status),
        ] {
            let failing = AppTokenFailingStore {
                inner: InMemorySecretStore::new(),
                fail_status,
            };
            let receipt = crate::BackupRestoreCoordinator::new(
                &location,
                &root.join("restore-workspace"),
                &root.join("platform-v2/media-blobs"),
                &failing,
            )
            .restore(
                OperationId::new(),
                std::io::Cursor::new(export.output.clone()),
                "backup password",
                TimestampMillis::new(7),
            )
            .await
            .expect("the restore succeeds without the token");
            assert_eq!(
                receipt.app_secret_failures,
                vec![crate::BackupAppSecretFailure {
                    purpose: hugging_face.clone(),
                    stage,
                    error: SecretStoreError::Backend(SecretBackendError::Unavailable {
                        reason: "simulated failure"
                    }),
                }]
            );
        }
        std::fs::remove_dir_all(root).expect("remove backup fixture");
    }
}
