use async_trait::async_trait;
use lettuce_jobs::handle::CancellationToken;
use lettuce_media::{
    LocalSyncMediaStore, MediaAssetRepository, MediaBlobRepository, MediaStoreError,
};
use lettuce_sync::{MAX_SYNC_BLOB_CHUNK_BYTES, MediaSyncError, MediaSyncRepository, SyncBlobChunk};
use lettuce_types::{ContentHash, TimestampMillis};

#[async_trait]
pub trait AuthenticatedMediaSyncTransport: Send {
    /// One chunk of a blob, or `None` when the peer cannot serve it (the
    /// asset is skipped and its batch stays pending).
    async fn fetch_blob_chunk(
        &mut self,
        content_hash: &ContentHash,
        offset: u64,
        max_bytes: usize,
        cancellation: &CancellationToken,
    ) -> Result<Option<SyncBlobChunk>, MediaSyncTransportError>;

    /// Ends the media phase: tells the peer this side fetched everything and
    /// keeps serving its blob requests until the peer says the same.
    async fn finish_media(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<(), MediaSyncTransportError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MediaSyncTransportError {
    #[error("media sync transport was cancelled")]
    Cancelled,
    #[error("media sync peer disconnected")]
    Disconnected,
    #[error("sync peer stopped sending during transfer")]
    PeerStalled,
    #[error("media sync transport protocol failed")]
    Protocol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaSyncReport {
    pub received_assets: usize,
    pub received_blobs: usize,
    pub received_bytes: u64,
    pub unavailable_assets: usize,
}

#[derive(Debug)]
pub struct SyncMediaCoordinator<'a, R: ?Sized, BR, AR> {
    repository: &'a R,
    media: &'a LocalSyncMediaStore<BR, AR>,
}

impl<'a, R: ?Sized, BR, AR> SyncMediaCoordinator<'a, R, BR, AR> {
    #[must_use]
    pub const fn new(repository: &'a R, media: &'a LocalSyncMediaStore<BR, AR>) -> Self {
        Self { repository, media }
    }
}

impl<R, BR, AR> SyncMediaCoordinator<'_, R, BR, AR>
where
    R: MediaSyncRepository + ?Sized,
    BR: MediaBlobRepository,
    AR: MediaAssetRepository,
{
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run<T>(
        &self,
        transport: &mut T,
        cancellation: &CancellationToken,
        now: TimestampMillis,
    ) -> Result<MediaSyncReport, SyncMediaExchangeError>
    where
        T: AuthenticatedMediaSyncTransport + ?Sized,
    {
        self.run_with_progress(transport, cancellation, now, |_| {})
            .await
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run_with_progress<T, F>(
        &self,
        transport: &mut T,
        cancellation: &CancellationToken,
        now: TimestampMillis,
        mut progress: F,
    ) -> Result<MediaSyncReport, SyncMediaExchangeError>
    where
        T: AuthenticatedMediaSyncTransport + ?Sized,
        F: FnMut(&MediaSyncReport) + Send,
    {
        check_cancelled(cancellation)?;
        let mut report = MediaSyncReport {
            received_assets: 0,
            received_blobs: 0,
            received_bytes: 0,
            unavailable_assets: 0,
        };
        let mut completed_hashes = Vec::<ContentHash>::new();
        let mut after = None;
        let mut attempted_hashes = std::collections::BTreeSet::new();
        loop {
            check_cancelled(cancellation)?;
            let pending = self
                .repository
                .pending_media(after)
                .map_err(SyncMediaExchangeError::Catalog)?;
            if pending.is_empty() {
                break;
            }
            'assets: for asset in &pending {
                after = Some(asset.asset.id);
                check_cancelled(cancellation)?;
                let mut offset = self
                    .media
                    .receive_offset(asset)
                    .map_err(SyncMediaExchangeError::Media)?;
                let transferred = offset < asset.blob.byte_size;
                if transferred && !attempted_hashes.insert(asset.blob.content_hash.to_string()) {
                    self.repository
                        .keep_unavailable_image(asset)
                        .map_err(SyncMediaExchangeError::Catalog)?;
                    report.unavailable_assets += 1;
                    progress(&report);
                    continue 'assets;
                }
                while offset < asset.blob.byte_size {
                    check_cancelled(cancellation)?;
                    let chunk = transport
                        .fetch_blob_chunk(
                            &asset.blob.content_hash,
                            offset,
                            MAX_SYNC_BLOB_CHUNK_BYTES,
                            cancellation,
                        )
                        .await
                        .map_err(SyncMediaExchangeError::Transport)?;
                    let Some(chunk) = chunk else {
                        self.repository
                            .keep_unavailable_image(asset)
                            .map_err(SyncMediaExchangeError::Catalog)?;
                        report.unavailable_assets += 1;
                        progress(&report);
                        continue 'assets;
                    };
                    chunk
                        .validate(&asset.blob.content_hash, offset)
                        .map_err(SyncMediaExchangeError::Catalog)?;
                    let next = offset
                        .checked_add(u64::try_from(chunk.bytes.len()).map_err(|_| {
                            SyncMediaExchangeError::Catalog(MediaSyncError::InvalidChunk {
                                reason: "chunk length does not fit in u64",
                            })
                        })?)
                        .ok_or(SyncMediaExchangeError::Catalog(
                            MediaSyncError::InvalidChunk {
                                reason: "chunk offset overflowed",
                            },
                        ))?;
                    if next > asset.blob.byte_size
                        || chunk.complete != (next == asset.blob.byte_size)
                    {
                        return Err(SyncMediaExchangeError::Catalog(
                            MediaSyncError::InvalidChunk {
                                reason: "chunk ends past the asset size or completes early",
                            },
                        ));
                    }
                    offset = self
                        .media
                        .append_sync_chunk(asset, offset, &chunk.bytes)
                        .map_err(SyncMediaExchangeError::Media)?;
                    report.received_bytes = report
                        .received_bytes
                        .saturating_add(u64::try_from(chunk.bytes.len()).unwrap_or(u64::MAX));
                    progress(&report);
                }
                check_cancelled(cancellation)?;
                self.media
                    .finish_sync_asset(asset, now)
                    .map_err(SyncMediaExchangeError::Media)?;
                report.received_assets = report.received_assets.saturating_add(1);
                if transferred && !completed_hashes.contains(&asset.blob.content_hash) {
                    completed_hashes.push(asset.blob.content_hash.clone());
                    report.received_blobs = report.received_blobs.saturating_add(1);
                }
                progress(&report);
            }
        }
        check_cancelled(cancellation)?;
        transport
            .finish_media(cancellation)
            .await
            .map_err(SyncMediaExchangeError::Transport)?;
        self.repository
            .retry_deferred_changes(now)
            .map_err(SyncMediaExchangeError::Catalog)?;
        Ok(report)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SyncMediaExchangeError {
    #[error("media sync exchange was cancelled")]
    Cancelled,
    #[error("media sync catalog failed: {0}")]
    Catalog(MediaSyncError),
    #[error("media sync storage failed: {0}")]
    Media(MediaStoreError),
    #[error("media sync transport failed: {0}")]
    Transport(MediaSyncTransportError),
}

fn check_cancelled(cancellation: &CancellationToken) -> Result<(), SyncMediaExchangeError> {
    if cancellation.is_cancelled() {
        Err(SyncMediaExchangeError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lettuce_characters::{
        Persona, PersonaMedia, PersonaMediaLink, PersonaMediaSlot, PersonaRepository,
    };
    use lettuce_database::Database;
    use lettuce_media::{
        AssetKind, AssetOrigin, AssetProvenanceV1, IngestRequest, LocalMediaBlobStore,
        RetentionClass,
    };
    use lettuce_platform::{DirectorySnapshot, FilesystemAuthority, ManagedRoot};
    use lettuce_sync::{
        CanonicalMediaAsset, CausalFrontier, IncomingBatchState, IncomingChangeRepository,
        LocalChangeJournal, MAX_INCOMING_CHANGES, MAX_INCOMING_PAYLOAD_BYTES, canonical_batch_hash,
    };
    use lettuce_types::{OperationId, Revision};

    struct SourceTransport<'a> {
        catalog: Vec<CanonicalMediaAsset>,
        store: &'a LocalSyncMediaStore<Database, Database>,
        disconnect_after_first: bool,
        fetched: usize,
        first_offset: Option<u64>,
    }

    #[async_trait]
    impl AuthenticatedMediaSyncTransport for SourceTransport<'_> {
        async fn finish_media(
            &mut self,
            _: &CancellationToken,
        ) -> Result<(), MediaSyncTransportError> {
            Ok(())
        }

        async fn fetch_blob_chunk(
            &mut self,
            content_hash: &ContentHash,
            offset: u64,
            max_bytes: usize,
            _: &CancellationToken,
        ) -> Result<Option<SyncBlobChunk>, MediaSyncTransportError> {
            self.first_offset.get_or_insert(offset);
            if self.disconnect_after_first && self.fetched == 1 {
                return Err(MediaSyncTransportError::Disconnected);
            }
            self.fetched += 1;
            let requested = if self.disconnect_after_first {
                max_bytes.min(16)
            } else {
                max_bytes
            };
            let bytes = self
                .store
                .read_sync_chunk(content_hash, offset, requested)
                .map_err(|_| MediaSyncTransportError::Protocol)?;
            let complete = offset + u64::try_from(bytes.len()).unwrap_or(u64::MAX)
                == self.catalog[0].blob.byte_size;
            Ok(Some(SyncBlobChunk {
                content_hash: content_hash.clone(),
                offset,
                bytes,
                complete,
            }))
        }
    }

    fn png_fixture() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&2_u32.to_be_bytes());
        bytes.extend_from_slice(&3_u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(b"shared persona image bytes");
        bytes
    }

    fn media_paths(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("sync-media-{label}-{}", OperationId::new()));
        std::fs::create_dir_all(&root).expect("media root");
        let database = root.join("state.sqlite3");
        (root, database)
    }

    fn ingest_store(
        path: &std::path::Path,
        database: &std::path::Path,
    ) -> LocalMediaBlobStore<Database, Database> {
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(path).expect("snapshot"))
            .expect("authority");
        LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            Database::open(database).expect("blob database"),
            Database::open(database).expect("asset database"),
        )
    }

    fn sync_store(
        path: &std::path::Path,
        database: &std::path::Path,
    ) -> LocalSyncMediaStore<Database, Database> {
        LocalSyncMediaStore::open(
            path.join("platform-v2/media-blobs"),
            Database::open(database).expect("blob database"),
            Database::open(database).expect("asset database"),
        )
        .expect("sync media store")
    }

    struct PagedMedia {
        assets: Vec<CanonicalMediaAsset>,
        pages: std::sync::atomic::AtomicUsize,
    }

    impl MediaSyncRepository for PagedMedia {
        fn pending_media(
            &self,
            after: Option<lettuce_types::AssetId>,
        ) -> Result<Vec<CanonicalMediaAsset>, MediaSyncError> {
            self.pages
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self
                .assets
                .iter()
                .filter(|asset| {
                    after.is_none_or(|after| asset.asset.id.to_string() > after.to_string())
                })
                .take(lettuce_sync::MAX_SYNC_MEDIA_ASSETS)
                .cloned()
                .collect())
        }

        fn keep_unavailable_image(
            &self,
            _: &lettuce_sync::CanonicalMediaAsset,
        ) -> Result<(), MediaSyncError> {
            Ok(())
        }

        fn retry_deferred_changes(&self, _: TimestampMillis) -> Result<usize, MediaSyncError> {
            Ok(0)
        }
    }

    struct UnavailableMedia {
        requests: Vec<ContentHash>,
    }

    #[async_trait]
    impl AuthenticatedMediaSyncTransport for UnavailableMedia {
        async fn fetch_blob_chunk(
            &mut self,
            hash: &ContentHash,
            _: u64,
            _: usize,
            _: &CancellationToken,
        ) -> Result<Option<SyncBlobChunk>, MediaSyncTransportError> {
            self.requests.push(hash.clone());
            Ok(None)
        }

        async fn finish_media(
            &mut self,
            _: &CancellationToken,
        ) -> Result<(), MediaSyncTransportError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn unavailable_media_visits_every_page_without_repeating_a_hash() {
        let (source_root, source_path) = media_paths("paged-source");
        let (target_root, target_path) = media_paths("paged-target");
        let source = ingest_store(&source_root, &source_path);
        let bytes = png_fixture();
        let image = source
            .ingest(
                bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::AvatarOriginal,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("image");
        let source_sync = sync_store(&source_root, &source_path);
        let original = source_sync.snapshot(image.asset.id).expect("snapshot");
        let mut assets = (0..300)
            .map(|_| {
                let mut asset = original.clone();
                asset.asset.id = lettuce_types::AssetId::new();
                asset
            })
            .collect::<Vec<_>>();
        assets.sort_by_key(|asset| asset.asset.id.to_string());
        let repository = PagedMedia {
            assets,
            pages: Default::default(),
        };
        let target_sync = sync_store(&target_root, &target_path);
        let mut transport = UnavailableMedia {
            requests: Vec::new(),
        };
        let report = SyncMediaCoordinator::new(&repository, &target_sync)
            .run(
                &mut transport,
                &CancellationToken::new(),
                TimestampMillis::new(1),
            )
            .await
            .expect("completed with unavailable media");
        assert_eq!(report.unavailable_assets, 300);
        assert!(repository.pages.load(std::sync::atomic::Ordering::Relaxed) > 1);
        assert_eq!(transport.requests.len(), 1);
        drop(target_sync);
        drop(source_sync);
        drop(source);
        std::fs::remove_dir_all(target_root).expect("target cleanup");
        std::fs::remove_dir_all(source_root).expect("source cleanup");
    }

    #[tokio::test]
    async fn deferred_persona_media_resumes_and_materializes_the_persona() {
        let (source_root, source_path) = media_paths("source");
        let (target_root, target_path) = media_paths("target");
        let source = Database::open(&source_path).expect("source database");
        let target = Database::open(&target_path).expect("target database");
        let ingest = ingest_store(&source_root, &source_path);
        let bytes = png_fixture();
        let avatar = ingest
            .ingest(
                bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::AvatarOriginal,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("avatar");
        let design = ingest
            .ingest(
                bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::Illustration,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("design reference");
        assert_eq!(avatar.blob.id, design.blob.id);
        let persona = PersonaRepository::create(
            &source,
            Persona {
                id: lettuce_types::PersonaId::new(),
                status: lettuce_characters::LifecycleStatus::Active,
                title: "Synced persona".into(),
                description: "Carries two shared image references".into(),
                intro: None,
                nickname: None,
                design_description: None,
                avatar_crop: None,
                image_recommendation: None,
                media: PersonaMedia {
                    links: vec![
                        PersonaMediaLink {
                            asset_id: avatar.asset.id,
                            slot: PersonaMediaSlot::Avatar,
                            ordinal: 0,
                        },
                        PersonaMediaLink {
                            asset_id: design.asset.id,
                            slot: PersonaMediaSlot::DesignReference,
                            ordinal: 0,
                        },
                    ],
                },
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(10),
                updated_at: TimestampMillis::new(10),
            },
        )
        .expect("persona");
        let outgoing = source
            .outbound_changes(
                &CausalFrontier::new(),
                MAX_INCOMING_CHANGES,
                MAX_INCOMING_PAYLOAD_BYTES,
            )
            .expect("outgoing changes");
        assert_eq!(outgoing.changes.len(), 3);
        let batch_id = OperationId::new();
        target
            .stage_incoming_batch(
                source
                    .local_device_id(TimestampMillis::new(11))
                    .expect("source identity"),
                batch_id,
                &canonical_batch_hash(&outgoing.changes),
                &outgoing.changes,
                TimestampMillis::new(11),
            )
            .expect("stage batch");
        assert_eq!(
            target
                .apply_incoming_batch(batch_id, TimestampMillis::new(11))
                .expect("batch with deferred media")
                .state,
            IncomingBatchState::Committed
        );
        assert!(
            PersonaRepository::get(&target, persona.id)
                .expect("target persona read")
                .is_none()
        );

        let source_sync = sync_store(&source_root, &source_path);
        let target_sync = sync_store(&target_root, &target_path);
        let catalog = vec![
            source_sync
                .snapshot(avatar.asset.id)
                .expect("avatar snapshot"),
            source_sync
                .snapshot(design.asset.id)
                .expect("design snapshot"),
        ];
        let mut interrupted = SourceTransport {
            catalog: catalog.clone(),
            store: &source_sync,
            disconnect_after_first: true,
            fetched: 0,
            first_offset: None,
        };
        let coordinator = SyncMediaCoordinator::new(&target, &target_sync);
        assert!(matches!(
            coordinator
                .run(
                    &mut interrupted,
                    &CancellationToken::new(),
                    TimestampMillis::new(12)
                )
                .await,
            Err(SyncMediaExchangeError::Transport(
                MediaSyncTransportError::Disconnected
            ))
        ));

        drop(target_sync);
        let reopened_sync = sync_store(&target_root, &target_path);
        let mut resumed = SourceTransport {
            catalog,
            store: &source_sync,
            disconnect_after_first: false,
            fetched: 0,
            first_offset: None,
        };
        let report = SyncMediaCoordinator::new(&target, &reopened_sync)
            .run(
                &mut resumed,
                &CancellationToken::new(),
                TimestampMillis::new(13),
            )
            .await
            .expect("resumed media exchange");
        assert_eq!(resumed.first_offset, Some(16));
        assert_eq!(report.received_assets, 2);
        assert_eq!(report.received_blobs, 1);
        assert_eq!(
            target
                .apply_incoming_batch(batch_id, TimestampMillis::new(14))
                .expect("apply resumed batch")
                .state,
            IncomingBatchState::Committed
        );
        assert_eq!(
            PersonaRepository::get(&target, persona.id).expect("target persona"),
            Some(persona)
        );
        let target_avatar = MediaAssetRepository::get(&target, avatar.asset.id)
            .expect("target avatar")
            .expect("avatar exists");
        let target_design = MediaAssetRepository::get(&target, design.asset.id)
            .expect("target design")
            .expect("design exists");
        assert_eq!(target_avatar.blob_id, target_design.blob_id);
        assert_eq!(
            reopened_sync
                .read_sync_chunk(&avatar.blob.content_hash, 0, bytes.len())
                .expect("target bytes"),
            bytes
        );
    }
}
