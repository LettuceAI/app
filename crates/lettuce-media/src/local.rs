//! A bounded, local content-addressed media ingestion/use-case adapter.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use blake3::Hash;
use lettuce_platform::{
    ConfinedInstallStore, InstallPreparation, ManagedFiles, ObjectKey, ObjectKind,
    ParentSyncStatus, PlatformError, ReadCapability, ReadHandle, WriteCapability,
};
use lettuce_types::{AssetId, ContentHash, MediaBlobId, Revision, TimestampMillis};

use crate::{
    AssetKind, AssetOrigin, AssetProvenanceV1, BlobState, MediaAsset, MediaAssetRepository,
    MediaAssetRepositoryError, MediaBlob, MediaBlobRepository, MediaBlobRepositoryError, MediaKind,
    RetentionClass,
};

/// A malformed-input guard, equal to the largest entry a backup can carry so
/// every stored object stays restorable.
pub const MAX_MEDIA_BLOB_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const _: () = assert!(MAX_MEDIA_BLOB_BYTES == lettuce_platform::MAX_MANAGED_READ_BYTES);
pub const MAX_SYNC_MEDIA_CHUNK_BYTES: usize = 1024 * 1024;
/// Image dimensions are read from bounded headers only; no decoder is used.
/// This guards downstream decoders from pathological allocation requests.
const MAX_IMAGE_PIXELS: u64 = 100_000_000;
const BLOB_VALIDATION_VERSION: u32 = 1;

static BLOB_LIFECYCLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn blob_lifecycle() -> std::sync::MutexGuard<'static, ()> {
    BLOB_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

static OBJECT_PINS: std::sync::Mutex<std::collections::BTreeMap<String, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn object_pins() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<String, usize>> {
    OBJECT_PINS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// While held, the pinned objects' files are not deleted: a released one
/// stays for a later sweep and a sweep skips it. A backup export holds one
/// for the objects its catalog snapshot names, a restore for the objects it
/// installs, until it has read or written them all.
#[derive(Debug)]
pub struct MediaObjectPin {
    hashes: Vec<String>,
}

impl Drop for MediaObjectPin {
    fn drop(&mut self) {
        let mut pins = object_pins();
        for hash in &self.hashes {
            if let Some(count) = pins.get_mut(hash) {
                *count -= 1;
                if *count == 0 {
                    pins.remove(hash);
                }
            }
        }
    }
}

/// Runs `read`, which returns a value and the objects it names, and pins
/// those objects before any deletion can run: no object is deleted between
/// the read and the pin.
pub fn pin_media_objects<T, E>(
    read: impl FnOnce() -> Result<(T, Vec<ContentHash>), E>,
) -> Result<(T, MediaObjectPin), E> {
    let _lifecycle = blob_lifecycle();
    let (value, hashes) = read()?;
    let hashes: Vec<String> = hashes
        .into_iter()
        .map(|hash| hash.as_str().to_owned())
        .collect();
    let mut pins = object_pins();
    for hash in &hashes {
        *pins.entry(hash.clone()).or_insert(0) += 1;
    }
    Ok((value, MediaObjectPin { hashes }))
}

fn object_pinned(hash: &ContentHash) -> bool {
    object_pins().contains_key(hash.as_str())
}

/// Input metadata supplied by the logical asset owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestRequest {
    pub asset_kind: AssetKind,
    pub origin: AssetOrigin,
    pub retention: RetentionClass,
    pub provenance: AssetProvenanceV1,
    pub declared_mime_type: Option<String>,
}

impl IngestRequest {
    #[must_use]
    pub fn new(
        asset_kind: AssetKind,
        origin: AssetOrigin,
        retention: RetentionClass,
        provenance: AssetProvenanceV1,
    ) -> Self {
        Self {
            asset_kind,
            origin,
            retention,
            provenance,
            declared_mime_type: None,
        }
    }

    #[must_use]
    pub fn with_declared_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.declared_mime_type = Some(mime_type.into());
        self
    }
}

/// The result of ingestion. A blob may be shared by many logically distinct
/// assets, so callers receive both records without receiving a native path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestedMedia {
    pub asset: MediaAsset,
    pub blob: MediaBlob,
}

/// A stored object the catalog no longer keeps, identified by its content.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReleasedMediaObject {
    pub content_hash: ContentHash,
    pub byte_size: u64,
}

/// How many object files a removal deleted, how many bytes they held, how
/// many could not be deleted, and how many released objects were left for a
/// later sweep because they were pinned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaObjectRemoval {
    pub removed: u64,
    pub freed_bytes: u64,
    pub failed: u64,
    pub deferred: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncMediaAsset {
    pub asset: MediaAsset,
    pub blob: MediaBlob,
}

impl SyncMediaAsset {
    pub fn validate(&self) -> Result<(), MediaStoreError> {
        self.asset
            .validate_for_blob_kind(self.blob.kind)
            .map_err(|_| MediaStoreError::InvalidMetadata {
                reason: "asset is incompatible with the blob kind",
            })?;
        self.blob
            .validate()
            .map_err(|_| MediaStoreError::InvalidMetadata {
                reason: "blob failed validation",
            })?;
        if self.asset.blob_id != self.blob.id || self.blob.state != BlobState::Ready {
            return Err(MediaStoreError::InvalidMetadata {
                reason: "asset does not reference the ready blob",
            });
        }
        Ok(())
    }
}

/// A ready asset opened through a descriptor-backed managed read handle.
pub struct OpenedMediaAsset {
    pub asset: MediaAsset,
    pub blob: MediaBlob,
    pub reader: ReadHandle,
}

impl std::fmt::Debug for OpenedMediaAsset {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenedMediaAsset")
            .field("asset", &self.asset)
            .field("blob", &self.blob)
            .field("reader", &self.reader)
            .finish()
    }
}

/// Redacted service errors. None of the variants carry input bytes, native
/// paths, URIs, provenance labels or provider/source data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MediaStoreError {
    #[error("some unused media objects could not be removed")]
    ObjectRemovalFailed,
    #[error("media input could not be read: {reason}")]
    InputRead { reason: &'static str },
    #[error("media input is empty")]
    EmptyInput,
    #[error("media input exceeds the bounded object limit")]
    InputTooLarge,
    #[error("media input format is not allowlisted")]
    UnsupportedFormat,
    #[error("media input has an invalid or truncated header: {reason}")]
    InvalidHeader { reason: &'static str },
    #[error("media input kind does not match the requested asset kind")]
    KindMismatch,
    #[error("media input MIME type does not match its detected format")]
    MimeMismatch,
    #[error("media input dimensions exceed the pixel limit")]
    PixelLimitExceeded,
    #[error("media input dimensions are invalid")]
    InvalidDimensions,
    #[error("media input metadata is invalid: {reason}")]
    InvalidMetadata { reason: &'static str },
    #[error("media timestamp could not be obtained")]
    Clock,
    #[error("media object could not be committed")]
    File(PlatformError),
    #[error("media object parent synchronization failed")]
    CommitSyncFailed,
    #[error("content-addressed object conflicts with an existing object")]
    ObjectConflict,
    #[error("media catalog operation failed after the object was committed: {reason}")]
    CatalogFailure { reason: &'static str },
    #[error("media asset was not found")]
    AssetNotFound,
    #[error("media blob was not found")]
    BlobNotFound,
    #[error("media blob is not ready")]
    NotReady,
    #[error("media asset and blob kinds are incompatible")]
    AssetBlobKindMismatch,
    #[error("media object is missing")]
    ObjectMissing,
    #[error("media object metadata do not match its catalog record")]
    ObjectMetadataMismatch,
    #[error("media repository returned invalid data: {reason}")]
    RepositoryData { reason: &'static str },
}

/// Local media blob service. The only filesystem authority it receives is the
/// purpose-scoped `MediaBlobs` capabilities minted by composition.
pub struct LocalMediaBlobStore<BR, AR> {
    files: ManagedFiles,
    read_capability: ReadCapability,
    write_capability: WriteCapability,
    blobs: BR,
    assets: AR,
}

pub struct LocalSyncMediaStore<BR, AR> {
    files: ConfinedInstallStore,
    blobs: BR,
    assets: AR,
}

impl<BR, AR> std::fmt::Debug for LocalSyncMediaStore<BR, AR> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LocalSyncMediaStore(<confined media root>)")
    }
}

impl<BR, AR> LocalSyncMediaStore<BR, AR> {
    pub fn open(root: impl AsRef<Path>, blobs: BR, assets: AR) -> Result<Self, MediaStoreError> {
        Ok(Self {
            files: ConfinedInstallStore::open(root).map_err(MediaStoreError::File)?,
            blobs,
            assets,
        })
    }
}

impl<BR, AR> LocalSyncMediaStore<BR, AR>
where
    BR: MediaBlobRepository,
    AR: MediaAssetRepository,
{
    pub fn snapshot(&self, asset_id: AssetId) -> Result<crate::SyncMediaAsset, MediaStoreError> {
        let asset = self
            .assets
            .get(asset_id)
            .map_err(|_| MediaStoreError::RepositoryData {
                reason: "asset lookup in the catalog failed",
            })?
            .ok_or(MediaStoreError::AssetNotFound)?;
        let blob = self
            .blobs
            .get(asset.blob_id)
            .map_err(|_| MediaStoreError::RepositoryData {
                reason: "blob lookup in the catalog failed",
            })?
            .ok_or(MediaStoreError::BlobNotFound)?;
        if blob.state != BlobState::Ready || asset.kind.blob_kind() != blob.kind {
            return Err(MediaStoreError::NotReady);
        }
        let mut file = self
            .files
            .inspect(&object_key(&blob.content_hash)?)
            .map_err(MediaStoreError::File)?
            .ok_or(MediaStoreError::ObjectMissing)?;
        if file.len() != blob.byte_size || hash_reader(&mut file)? != blob.content_hash {
            return Err(MediaStoreError::ObjectMetadataMismatch);
        }
        Ok(crate::SyncMediaAsset { asset, blob })
    }

    pub fn receive_offset(&self, value: &crate::SyncMediaAsset) -> Result<u64, MediaStoreError> {
        value.validate()?;
        match self.prepare(value)? {
            InstallPreparation::Installed(mut file) => {
                if file.len() != value.blob.byte_size
                    || hash_reader(&mut file)? != value.blob.content_hash
                {
                    return Err(MediaStoreError::ObjectConflict);
                }
                Ok(value.blob.byte_size)
            }
            InstallPreparation::Resume(file) => Ok(file.offset()),
        }
    }

    pub fn append_sync_chunk(
        &self,
        value: &crate::SyncMediaAsset,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, MediaStoreError> {
        if bytes.len() > crate::MAX_SYNC_MEDIA_CHUNK_BYTES {
            return Err(MediaStoreError::InputTooLarge);
        }
        match self.prepare(value)? {
            InstallPreparation::Installed(_) => {
                if offset == value.blob.byte_size && bytes.is_empty() {
                    Ok(offset)
                } else {
                    Err(MediaStoreError::ObjectConflict)
                }
            }
            InstallPreparation::Resume(mut file) => {
                if file.offset() != offset {
                    return Err(MediaStoreError::ObjectConflict);
                }
                file.append(bytes).map_err(MediaStoreError::File)
            }
        }
    }

    pub fn finish_sync_asset(
        &self,
        value: &crate::SyncMediaAsset,
        now: TimestampMillis,
    ) -> Result<IngestedMedia, MediaStoreError> {
        value.validate()?;
        let _lifecycle = blob_lifecycle();
        match self.prepare(value)? {
            InstallPreparation::Installed(mut file) => {
                if file.len() != value.blob.byte_size
                    || hash_reader(&mut file)? != value.blob.content_hash
                {
                    return Err(MediaStoreError::ObjectConflict);
                }
            }
            InstallPreparation::Resume(mut file) => {
                if file.offset() != value.blob.byte_size {
                    return Err(MediaStoreError::ObjectMetadataMismatch);
                }
                file.rewind().map_err(MediaStoreError::File)?;
                if hash_reader(&mut file)? != value.blob.content_hash {
                    file.restart().map_err(MediaStoreError::File)?;
                    return Err(MediaStoreError::ObjectConflict);
                }
                file.commit_new().map_err(MediaStoreError::File)?;
            }
        }
        let mut staged = value.blob.clone();
        staged.state = BlobState::Staged;
        staged.updated_at = now;
        let registered =
            self.blobs
                .register(staged)
                .map_err(|_| MediaStoreError::CatalogFailure {
                    reason: "registering the staged blob failed",
                })?;
        if registered.content_hash != value.blob.content_hash
            || registered.kind != value.blob.kind
            || registered.mime_type != value.blob.mime_type
            || registered.byte_size != value.blob.byte_size
            || registered.width != value.blob.width
            || registered.height != value.blob.height
            || registered.duration_ms != value.blob.duration_ms
            || registered.validation_version != value.blob.validation_version
        {
            return Err(MediaStoreError::CatalogFailure {
                reason: "registered blob differs from the synced blob metadata",
            });
        }
        let blob = match registered.state {
            BlobState::Ready => registered,
            BlobState::Missing => self
                .blobs
                .restore_missing_to_ready(registered.id, now)
                .map_err(|_| MediaStoreError::CatalogFailure {
                    reason: "restoring the missing blob to ready failed",
                })?,
            _ => self
                .blobs
                .finalize_staged_to_ready(registered.id, now)
                .map_err(|_| MediaStoreError::CatalogFailure {
                    reason: "finalizing the staged blob to ready failed",
                })?,
        };
        let mut asset = value.asset.clone();
        asset.blob_id = blob.id;
        let asset = match self.assets.create(asset.clone()) {
            Ok(asset) => asset,
            Err(MediaAssetRepositoryError::AlreadyExists) => {
                let existing = self
                    .assets
                    .get(asset.id)
                    .map_err(|_| MediaStoreError::CatalogFailure {
                        reason: "asset lookup after registration failed",
                    })?
                    .ok_or(MediaStoreError::CatalogFailure {
                        reason: "asset is missing after registration",
                    })?;
                let removed = self
                    .blobs
                    .get(existing.blob_id)
                    .ok()
                    .flatten()
                    .is_some_and(|blob| crate::is_removed_image(&blob.content_hash));
                if existing != asset && !removed {
                    return Err(MediaStoreError::CatalogFailure {
                        reason: "existing asset differs from the synced asset",
                    });
                }
                existing
            }
            Err(_) => {
                return Err(MediaStoreError::CatalogFailure {
                    reason: "creating the synced asset failed",
                });
            }
        };
        Ok(IngestedMedia { asset, blob })
    }

    pub fn read_sync_chunk(
        &self,
        hash: &ContentHash,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, MediaStoreError> {
        if max_bytes == 0 || max_bytes > crate::MAX_SYNC_MEDIA_CHUNK_BYTES {
            return Err(MediaStoreError::InputTooLarge);
        }
        let blob = self
            .blobs
            .find_by_hash(hash)
            .map_err(|_| MediaStoreError::RepositoryData {
                reason: "blob lookup by hash failed",
            })?
            .ok_or(MediaStoreError::BlobNotFound)?;
        if blob.state != BlobState::Ready || offset > blob.byte_size {
            return Err(MediaStoreError::NotReady);
        }
        let mut file = self
            .files
            .inspect(&object_key(hash)?)
            .map_err(MediaStoreError::File)?
            .ok_or(MediaStoreError::ObjectMissing)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| MediaStoreError::InputRead {
                reason: "seeking in the media object failed",
            })?;
        let remaining = usize::try_from(blob.byte_size - offset).unwrap_or(usize::MAX);
        let mut bytes = vec![0; max_bytes.min(remaining)];
        file.read_exact(&mut bytes)
            .map_err(|_| MediaStoreError::InputRead {
                reason: "reading the media object chunk failed",
            })?;
        Ok(bytes)
    }

    fn prepare(
        &self,
        value: &crate::SyncMediaAsset,
    ) -> Result<InstallPreparation, MediaStoreError> {
        value.validate()?;
        self.files
            .prepare(
                sync_partial_key(&value.blob.content_hash)?,
                object_key(&value.blob.content_hash)?,
                value.blob.byte_size,
            )
            .map_err(MediaStoreError::File)
    }
}

impl<BR, AR> std::fmt::Debug for LocalMediaBlobStore<BR, AR> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LocalMediaBlobStore(<managed capabilities>)")
    }
}

impl<BR, AR> LocalMediaBlobStore<BR, AR> {
    pub fn repositories(&self) -> (&BR, &AR) {
        (&self.blobs, &self.assets)
    }

    #[must_use]
    pub fn new(
        files: ManagedFiles,
        read_capability: ReadCapability,
        write_capability: WriteCapability,
        blobs: BR,
        assets: AR,
    ) -> Self {
        Self {
            files,
            read_capability,
            write_capability,
            blobs,
            assets,
        }
    }
}

impl<BR, AR> LocalMediaBlobStore<BR, AR>
where
    BR: MediaBlobRepository,
    AR: MediaAssetRepository,
{
    /// Reads, bounds, header-sniffs, content-addresses and catalogs one local
    /// image/audio object.
    pub fn ingest<R: Read>(
        &self,
        input: R,
        request: IngestRequest,
    ) -> Result<IngestedMedia, MediaStoreError> {
        self.ingest_with_id(AssetId::new(), input, request)
    }

    pub fn ingest_with_id<R: Read>(
        &self,
        asset_id: AssetId,
        input: R,
        request: IngestRequest,
    ) -> Result<IngestedMedia, MediaStoreError> {
        self.ingest_with_commit(input, request, |mut upload| {
            upload.asset.id = asset_id;
            if let Some(existing_asset) =
                self.assets
                    .get(asset_id)
                    .map_err(|_| MediaStoreError::CatalogFailure {
                        reason: "asset lookup before ingest failed",
                    })?
            {
                let existing_blob = self
                    .blobs
                    .get(existing_asset.blob_id)
                    .map_err(|_| MediaStoreError::CatalogFailure {
                        reason: "blob lookup for the existing asset failed",
                    })?
                    .ok_or(MediaStoreError::CatalogFailure {
                        reason: "existing asset has no blob record",
                    })?;
                if existing_asset.kind != upload.asset.kind
                    || existing_asset.origin != upload.asset.origin
                    || existing_asset.retention != upload.asset.retention
                    || existing_asset.provenance != upload.asset.provenance
                    || existing_asset.revision != Revision::INITIAL
                    || existing_blob.content_hash != upload.blob.content_hash
                    || existing_blob.kind != upload.blob.kind
                    || existing_blob.mime_type != upload.blob.mime_type
                    || existing_blob.byte_size != upload.blob.byte_size
                    || existing_blob.width != upload.blob.width
                    || existing_blob.height != upload.blob.height
                    || existing_blob.state != BlobState::Ready
                {
                    return Err(MediaStoreError::CatalogFailure {
                        reason: "existing blob differs from the uploaded content or is not ready",
                    });
                }
                return Ok(IngestedMedia {
                    asset: existing_asset,
                    blob: existing_blob,
                });
            }
            upload.blob.state = BlobState::Staged;
            let registered = self.blobs.register(upload.blob.clone()).map_err(|_| {
                MediaStoreError::CatalogFailure {
                    reason: "registering the uploaded blob failed",
                }
            })?;
            if registered.kind != upload.blob.kind
                || registered.mime_type != upload.blob.mime_type
                || registered.byte_size != upload.blob.byte_size
                || registered.width != upload.blob.width
                || registered.height != upload.blob.height
            {
                return Err(MediaStoreError::CatalogFailure {
                    reason: "registered blob differs from the uploaded blob metadata",
                });
            }
            let now = upload.asset.created_at;
            let blob = match registered.state {
                BlobState::Ready => registered,
                BlobState::Staged => self
                    .blobs
                    .finalize_staged_to_ready(registered.id, now)
                    .map_err(|_| MediaStoreError::CatalogFailure {
                        reason: "finalizing the staged blob to ready failed",
                    })?,
                BlobState::Missing => self
                    .blobs
                    .restore_missing_to_ready(registered.id, now)
                    .map_err(|_| MediaStoreError::CatalogFailure {
                        reason: "restoring the missing blob to ready failed",
                    })?,
                BlobState::Quarantined => {
                    return Err(MediaStoreError::CatalogFailure {
                        reason: "registered blob is quarantined",
                    });
                }
            };
            upload.asset.blob_id = blob.id;
            let asset = match self.assets.create(upload.asset.clone()) {
                Ok(asset) => asset,
                Err(MediaAssetRepositoryError::AlreadyExists) => {
                    let existing = self
                        .assets
                        .get(asset_id)
                        .map_err(|_| MediaStoreError::CatalogFailure {
                            reason: "asset lookup after an identity collision failed",
                        })?
                        .ok_or(MediaStoreError::CatalogFailure {
                            reason: "colliding asset has no record",
                        })?;
                    if existing.id != upload.asset.id
                        || existing.blob_id != upload.asset.blob_id
                        || existing.kind != upload.asset.kind
                        || existing.origin != upload.asset.origin
                        || existing.retention != upload.asset.retention
                        || existing.provenance != upload.asset.provenance
                        || existing.revision != Revision::INITIAL
                    {
                        return Err(MediaStoreError::CatalogFailure {
                            reason: "colliding asset differs from the uploaded asset",
                        });
                    }
                    existing
                }
                Err(_) => {
                    return Err(MediaStoreError::CatalogFailure {
                        reason: "creating the asset failed",
                    });
                }
            };
            Ok(IngestedMedia { asset, blob })
        })?
    }

    pub fn ingest_with_commit<R: Read, T>(
        &self,
        input: R,
        request: IngestRequest,
        commit: impl FnOnce(IngestedMedia) -> T,
    ) -> Result<T, MediaStoreError> {
        let (bytes, sniffed) = read_ingest(input, &request)?;
        let _lifecycle = blob_lifecycle();
        let now = TimestampMillis::now().map_err(|_| MediaStoreError::Clock)?;
        let content_hash = content_hash(blake3::hash(&bytes));
        let key = object_key(&content_hash)?;
        let blob = MediaBlob {
            id: MediaBlobId::new(),
            content_hash,
            kind: sniffed.kind,
            mime_type: sniffed.mime_type.into(),
            byte_size: bytes.len() as u64,
            width: sniffed.width,
            height: sniffed.height,
            duration_ms: None,
            validation_version: BLOB_VALIDATION_VERSION,
            state: BlobState::Ready,
            created_at: now,
            updated_at: now,
        };
        blob.validate()
            .map_err(|_| MediaStoreError::InvalidMetadata {
                reason: "blob failed validation",
            })?;
        let asset = MediaAsset::new(
            AssetId::new(),
            blob.id,
            request.asset_kind,
            request.origin,
            request.retention,
            request.provenance,
            Revision::INITIAL,
            now,
            now,
        )
        .map_err(|_| MediaStoreError::InvalidMetadata {
            reason: "asset failed validation",
        })?;
        self.commit_object(&key, blob.byte_size, &blob.content_hash, &bytes)?;
        Ok(commit(IngestedMedia { asset, blob }))
    }

    /// Deletes a ready blob's bytes once `release` has marked its catalog row
    /// missing, returning the freed size; `release` answers `false` when the
    /// blob must stay. Serialized with ingestion, so no asset gains the blob
    /// while its bytes go, and a later ingest of the same bytes restores it.
    pub fn release_blob(
        &self,
        blob_id: MediaBlobId,
        release: impl FnOnce(&MediaBlob) -> Result<bool, MediaStoreError>,
    ) -> Result<Option<u64>, MediaStoreError> {
        let _lifecycle = blob_lifecycle();
        let blob = self
            .blobs
            .get(blob_id)
            .map_err(|_| MediaStoreError::RepositoryData {
                reason: "blob lookup for release failed",
            })?
            .ok_or(MediaStoreError::BlobNotFound)?;
        if blob.state != BlobState::Ready || !release(&blob)? {
            return Ok(None);
        }
        let key = object_key(&blob.content_hash)?;
        let removed = self
            .files
            .remove_file(&self.write_capability, &key)
            .map_err(MediaStoreError::File)?;
        Ok(removed.then_some(blob.byte_size))
    }

    /// Runs `release`, which commits the catalog removal of blobs nothing
    /// references and returns their objects, then deletes those objects.
    /// Serialized with ingestion, so no asset can gain a released object
    /// before its bytes go. An object that cannot be deleted is counted as
    /// failed and stays behind for `sweep_orphan_objects`.
    pub fn remove_released_objects(
        &self,
        release: impl FnOnce() -> Result<Vec<ReleasedMediaObject>, MediaStoreError>,
    ) -> Result<MediaObjectRemoval, MediaStoreError> {
        let _lifecycle = blob_lifecycle();
        let mut removal = MediaObjectRemoval::default();
        for object in release()? {
            if object_pinned(&object.content_hash) {
                removal.deferred += 1;
            } else {
                self.remove_object(&object.content_hash, object.byte_size, &mut removal);
            }
        }
        Ok(removal)
    }

    /// Deletes every object file under the media root's `objects` tree
    /// whose content hash `retained` answers `false` for: the bytes a crash
    /// left behind after their catalog rows were removed. Only files named
    /// by a content hash at their content-addressed location are considered,
    /// and everything outside `objects` (partial sync and restore files) is
    /// left alone. Serialized with ingestion, so an object being ingested is
    /// never taken for an orphan.
    pub fn sweep_orphan_objects(
        &self,
        mut retained: impl FnMut(&ContentHash) -> Result<bool, MediaStoreError>,
    ) -> Result<MediaObjectRemoval, MediaStoreError> {
        let _lifecycle = blob_lifecycle();
        let mut removal = MediaObjectRemoval::default();
        for first in self.object_directories(&["objects"])? {
            for second in self.object_directories(&["objects", &first])? {
                let prefix = format!("{first}{second}");
                for entry in self.object_entries(&["objects", &first, &second])? {
                    if entry.kind != ObjectKind::File || !entry.name.starts_with(&prefix) {
                        continue;
                    }
                    let Ok(hash) = ContentHash::parse(entry.name.clone()) else {
                        continue;
                    };
                    if hash.as_str() != entry.name || object_pinned(&hash) || retained(&hash)? {
                        continue;
                    }
                    let size = self
                        .files
                        .metadata(&self.read_capability, &object_key(&hash)?)
                        .map_err(MediaStoreError::File)?
                        .len;
                    self.remove_object(&hash, size, &mut removal);
                }
            }
        }
        Ok(removal)
    }

    fn remove_object(&self, hash: &ContentHash, byte_size: u64, removal: &mut MediaObjectRemoval) {
        let removed = object_key(hash).and_then(|key| {
            self.files
                .remove_file(&self.write_capability, &key)
                .map_err(MediaStoreError::File)
        });
        match removed {
            Ok(true) => {
                removal.removed += 1;
                removal.freed_bytes += byte_size;
            }
            Ok(false) => {}
            Err(_) => removal.failed += 1,
        }
    }

    fn object_entries(
        &self,
        segments: &[&str],
    ) -> Result<Vec<lettuce_platform::DirectoryEntry>, MediaStoreError> {
        let key =
            ObjectKey::from_segments(segments.iter().copied()).map_err(MediaStoreError::File)?;
        match self.files.list_all(&self.read_capability, Some(&key)) {
            Ok(entries) => Ok(entries),
            Err(PlatformError::NotFound) => Ok(Vec::new()),
            Err(error) => Err(MediaStoreError::File(error)),
        }
    }

    pub fn contains_file(&self, target: &std::fs::File) -> Result<bool, MediaStoreError> {
        self.files
            .contains_file(&self.read_capability, target)
            .map_err(MediaStoreError::File)
    }

    fn object_directories(&self, segments: &[&str]) -> Result<Vec<String>, MediaStoreError> {
        Ok(self
            .object_entries(segments)?
            .into_iter()
            .filter(|entry| {
                entry.kind == ObjectKind::Directory
                    && entry.name.len() == 2
                    && entry
                        .name
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
            .map(|entry| entry.name)
            .collect())
    }

    /// Opens only a ready catalog asset and returns a descriptor-backed
    /// reader. An image the user deleted is reported as not found.
    pub fn open_ready(&self, asset_id: AssetId) -> Result<OpenedMediaAsset, MediaStoreError> {
        let asset = self
            .assets
            .get(asset_id)
            .map_err(|error| match error {
                MediaAssetRepositoryError::NotFound => MediaStoreError::AssetNotFound,
                _ => MediaStoreError::RepositoryData {
                    reason: "asset lookup failed",
                },
            })?
            .ok_or(MediaStoreError::AssetNotFound)?;
        let blob = self
            .blobs
            .get(asset.blob_id)
            .map_err(|error| match error {
                MediaBlobRepositoryError::NotFound => MediaStoreError::BlobNotFound,
                _ => MediaStoreError::RepositoryData {
                    reason: "blob lookup failed",
                },
            })?
            .ok_or(MediaStoreError::BlobNotFound)?;
        asset
            .validate()
            .map_err(|_| MediaStoreError::RepositoryData {
                reason: "stored asset failed validation",
            })?;
        if asset.kind.blob_kind() != blob.kind {
            return Err(MediaStoreError::AssetBlobKindMismatch);
        }
        if blob.state != BlobState::Ready {
            return Err(MediaStoreError::NotReady);
        }
        if crate::is_removed_image(&blob.content_hash) {
            return Err(MediaStoreError::AssetNotFound);
        }
        let key = object_key(&blob.content_hash)?;
        let metadata =
            self.files
                .metadata(&self.read_capability, &key)
                .map_err(|error| match error {
                    PlatformError::NotFound => MediaStoreError::ObjectMissing,
                    other => MediaStoreError::File(other),
                })?;
        if metadata.kind != ObjectKind::File {
            return Err(MediaStoreError::ObjectMetadataMismatch);
        }
        if metadata.len != blob.byte_size {
            return Err(MediaStoreError::ObjectMetadataMismatch);
        }
        let reader =
            self.files
                .open_read(&self.read_capability, &key)
                .map_err(|error| match error {
                    PlatformError::NotFound => MediaStoreError::ObjectMissing,
                    other => MediaStoreError::File(other),
                })?;
        Ok(OpenedMediaAsset {
            asset,
            blob,
            reader,
        })
    }

    fn commit_object(
        &self,
        key: &ObjectKey,
        expected_size: u64,
        expected_hash: &ContentHash,
        bytes: &[u8],
    ) -> Result<(), MediaStoreError> {
        let mut staged = self
            .files
            .stage_new(&self.write_capability, key.clone())
            .map_err(MediaStoreError::File)?;
        std::io::Write::write_all(&mut staged, bytes).map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidInput {
                MediaStoreError::InputTooLarge
            } else {
                MediaStoreError::InputRead {
                    reason: "writing the staged object failed",
                }
            }
        })?;
        match staged.commit() {
            Ok(receipt) => {
                require_available_parent(receipt.parent_sync)?;
                Ok(())
            }
            Err(PlatformError::Conflict) => {
                let metadata = self
                    .files
                    .metadata(&self.read_capability, key)
                    .map_err(MediaStoreError::File)?;
                if metadata.kind != ObjectKind::File || metadata.len != expected_size {
                    Err(MediaStoreError::ObjectConflict)
                } else {
                    let mut existing = self
                        .files
                        .open_read(&self.read_capability, key)
                        .map_err(MediaStoreError::File)?;
                    let existing =
                        hash_reader(&mut existing).map_err(|_| MediaStoreError::ObjectConflict)?;
                    if existing == *expected_hash {
                        Ok(())
                    } else {
                        Err(MediaStoreError::ObjectConflict)
                    }
                }
            }
            Err(error) => Err(MediaStoreError::File(error)),
        }
    }
}

fn require_available_parent(status: ParentSyncStatus) -> Result<(), MediaStoreError> {
    if status == ParentSyncStatus::Failed {
        Err(MediaStoreError::CommitSyncFailed)
    } else {
        Ok(())
    }
}

fn read_bounded<R: Read>(mut input: R) -> Result<Vec<u8>, MediaStoreError> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|_| MediaStoreError::InputRead {
                reason: "reading the media input failed",
            })?;
        if read == 0 {
            break;
        }
        if (bytes.len() as u64).saturating_add(read as u64) > MAX_MEDIA_BLOB_BYTES {
            return Err(MediaStoreError::InputTooLarge);
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    if bytes.is_empty() {
        Err(MediaStoreError::EmptyInput)
    } else {
        Ok(bytes)
    }
}

fn read_ingest<R: Read>(
    input: R,
    request: &IngestRequest,
) -> Result<(Vec<u8>, SniffedMedia), MediaStoreError> {
    request
        .provenance
        .validate()
        .map_err(|_| MediaStoreError::InvalidMetadata {
            reason: "provenance failed validation",
        })?;
    let bytes = read_bounded(input)?;
    let sniffed = if request.asset_kind == AssetKind::SourceDocument {
        sniff_document(&bytes)?
    } else {
        sniff(&bytes)?
    };
    if sniffed.kind != request.asset_kind.blob_kind() {
        return Err(MediaStoreError::KindMismatch);
    }
    if let Some(declared) = &request.declared_mime_type
        && !mime_matches(declared, sniffed.mime_type)
    {
        return Err(MediaStoreError::MimeMismatch);
    }
    Ok((bytes, sniffed))
}

#[derive(Debug, Clone, Copy)]
struct SniffedMedia {
    kind: MediaKind,
    mime_type: &'static str,
    width: Option<u32>,
    height: Option<u32>,
}

// This is bounded signature/header sniffing only. It does not decode bodies,
// verify CRCs or prove that a complete media stream is present.
fn sniff_document(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    let mime_type = if bytes.starts_with(b"%PDF-") {
        if bytes.len() < 8
            || !matches!(
                &bytes[5..8],
                b"1.0" | b"1.1" | b"1.2" | b"1.3" | b"1.4" | b"1.5" | b"1.6" | b"1.7" | b"2.0"
            )
        {
            return Err(MediaStoreError::InvalidHeader {
                reason: "pdf version is missing or unsupported",
            });
        }
        "application/pdf"
    } else {
        std::str::from_utf8(bytes).map_err(|_| MediaStoreError::UnsupportedFormat)?;
        "text/plain"
    };
    Ok(SniffedMedia {
        kind: MediaKind::Document,
        mime_type,
        width: None,
        height: None,
    })
}

/// The kind ingestion would record for these bytes, or `None` when it would
/// reject them as an unsupported image or audio format.
#[must_use]
pub fn sniff_media_kind(bytes: &[u8]) -> Option<MediaKind> {
    sniff(bytes).ok().map(|sniffed| sniffed.kind)
}

fn sniff(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return sniff_png(bytes);
    }
    if bytes.starts_with(b"\xff\xd8") {
        return sniff_jpeg(bytes);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return sniff_gif(bytes);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return sniff_webp(bytes);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
        return sniff_wav(bytes);
    }
    if bytes.starts_with(b"OggS") {
        return sniff_ogg(bytes);
    }
    if bytes.starts_with(b"fLaC") {
        return sniff_flac(bytes);
    }
    if bytes.get(4..8) == Some(b"ftyp") {
        return sniff_m4a(bytes);
    }
    if bytes.starts_with(b"ID3") || looks_like_mp3_frame(bytes) {
        return sniff_mp3(bytes);
    }
    Err(MediaStoreError::UnsupportedFormat)
}

fn sniff_png(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.len() < 24 || be_u32(&bytes[8..12])? != 13 {
        return Err(MediaStoreError::InvalidHeader {
            reason: "png header is truncated or has no 13 byte ihdr chunk",
        });
    }
    if &bytes[12..16] != b"IHDR" {
        return Err(MediaStoreError::InvalidHeader {
            reason: "png first chunk is not ihdr",
        });
    }
    dimensions(
        be_u32(&bytes[16..20])?,
        be_u32(&bytes[20..24])?,
        "image/png",
    )
}

fn sniff_gif(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.len() < 10 {
        return Err(MediaStoreError::InvalidHeader {
            reason: "gif header is truncated",
        });
    }
    dimensions(
        u32::from(le_u16(&bytes[6..8])?),
        u32::from(le_u16(&bytes[8..10])?),
        "image/gif",
    )
}

fn sniff_webp(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.len() < 20 || riff_size(bytes)? < 4 || riff_size(bytes)? > bytes.len() - 8 {
        return Err(MediaStoreError::InvalidHeader {
            reason: "webp riff header is truncated or its size is out of range",
        });
    }
    if &bytes[12..16] == b"VP8X" {
        if bytes.len() < 30 || le_u32(&bytes[16..20])? < 10 {
            return Err(MediaStoreError::InvalidHeader {
                reason: "webp vp8x chunk is truncated or too small",
            });
        }
        return dimensions(
            1 + (u32::from(bytes[24]) | (u32::from(bytes[25]) << 8) | (u32::from(bytes[26]) << 16)),
            1 + (u32::from(bytes[27]) | (u32::from(bytes[28]) << 8) | (u32::from(bytes[29]) << 16)),
            "image/webp",
        );
    }
    if &bytes[12..16] == b"VP8 " {
        if bytes.len() < 30 || bytes[23..26] != [0x9d, 0x01, 0x2a] {
            return Err(MediaStoreError::InvalidHeader {
                reason: "webp vp8 chunk is truncated or has no start code",
            });
        }
        return dimensions(
            u32::from(le_u16(&bytes[26..28])? & 0x3fff),
            u32::from(le_u16(&bytes[28..30])? & 0x3fff),
            "image/webp",
        );
    }
    if &bytes[12..16] == b"VP8L" {
        if bytes.len() < 25 || bytes[20] != 0x2f {
            return Err(MediaStoreError::InvalidHeader {
                reason: "webp vp8l chunk is truncated or has no signature",
            });
        }
        let bits = le_u32(&bytes[21..25])?;
        return dimensions(
            1 + (bits & 0x3fff),
            1 + ((bits >> 14) & 0x3fff),
            "image/webp",
        );
    }
    Err(MediaStoreError::InvalidHeader {
        reason: "webp chunk is not vp8, vp8l or vp8x",
    })
}

fn sniff_jpeg(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    let mut cursor = 2usize;
    while cursor < bytes.len() {
        while cursor < bytes.len() && bytes[cursor] == 0xff {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return Err(MediaStoreError::InvalidHeader {
                reason: "jpeg ends before a marker",
            });
        }
        let marker = bytes[cursor];
        cursor += 1;
        if marker == 0xda || marker == 0xd9 {
            return Err(MediaStoreError::InvalidHeader {
                reason: "jpeg reaches the scan or end marker before a frame header",
            });
        }
        if marker == 0x00 || marker == 0xff {
            continue;
        }
        if cursor + 2 > bytes.len() {
            return Err(MediaStoreError::InvalidHeader {
                reason: "jpeg segment length is truncated",
            });
        }
        let segment_length = usize::from(u16::from_be_bytes(
            bytes[cursor..cursor + 2]
                .try_into()
                .map_err(|_| MediaStoreError::InvalidHeader {
                    reason: "jpeg segment length cannot be read",
                })?,
        ));
        if segment_length < 2 || cursor + segment_length > bytes.len() {
            return Err(MediaStoreError::InvalidHeader {
                reason: "jpeg segment length is invalid or extends past the data",
            });
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if segment_length < 7 {
                return Err(MediaStoreError::InvalidHeader {
                    reason: "jpeg frame segment is too short",
                });
            }
            return dimensions(
                u32::from(be_u16(&bytes[cursor + 5..cursor + 7])?),
                u32::from(be_u16(&bytes[cursor + 3..cursor + 5])?),
                "image/jpeg",
            );
        }
        cursor += segment_length;
    }
    Err(MediaStoreError::InvalidHeader {
        reason: "jpeg has no frame header",
    })
}

fn sniff_wav(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.len() < 12 || riff_size(bytes)? < 4 || riff_size(bytes)? > bytes.len() - 8 {
        return Err(MediaStoreError::InvalidHeader {
            reason: "wav riff header is truncated or its size is out of range",
        });
    }
    let mut cursor = 12usize;
    let mut saw_format = false;
    while cursor + 8 <= bytes.len() {
        let size = usize::try_from(le_u32(&bytes[cursor + 4..cursor + 8])?).map_err(|_| {
            MediaStoreError::InvalidHeader {
                reason: "wav chunk size exceeds the platform size",
            }
        })?;
        let end = cursor
            .checked_add(8)
            .and_then(|value| value.checked_add(size));
        let Some(end) = end else {
            return Err(MediaStoreError::InvalidHeader {
                reason: "wav chunk size overflows",
            });
        };
        if end > bytes.len() {
            return Err(MediaStoreError::InvalidHeader {
                reason: "wav chunk extends past the data",
            });
        }
        if &bytes[cursor..cursor + 4] == b"fmt " {
            if size < 16
                || le_u16(&bytes[cursor + 8..cursor + 10])? == 0
                || le_u16(&bytes[cursor + 10..cursor + 12])? == 0
                || le_u32(&bytes[cursor + 12..cursor + 16])? == 0
            {
                return Err(MediaStoreError::InvalidHeader {
                    reason: "wav fmt chunk is too short or has zero fields",
                });
            }
            saw_format = true;
        }
        cursor = end + (size & 1);
    }
    if saw_format {
        Ok(SniffedMedia {
            kind: MediaKind::Audio,
            mime_type: "audio/wav",
            width: None,
            height: None,
        })
    } else {
        Err(MediaStoreError::InvalidHeader {
            reason: "wav has no fmt chunk",
        })
    }
}

fn sniff_ogg(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.len() < 27 || bytes[4] != 0 || bytes[26] == 0 {
        return Err(MediaStoreError::InvalidHeader {
            reason: "ogg page header is truncated or malformed",
        });
    }
    let end = 27usize + usize::from(bytes[26]);
    if end > bytes.len() {
        return Err(MediaStoreError::InvalidHeader {
            reason: "ogg segment table extends past the data",
        });
    }
    let payload = bytes[27..end]
        .iter()
        .map(|value| usize::from(*value))
        .sum::<usize>();
    if end
        .checked_add(payload)
        .is_none_or(|value| value > bytes.len())
    {
        return Err(MediaStoreError::InvalidHeader {
            reason: "ogg page payload extends past the data",
        });
    }
    Ok(SniffedMedia {
        kind: MediaKind::Audio,
        mime_type: "audio/ogg",
        width: None,
        height: None,
    })
}

fn sniff_flac(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.len() < 8 {
        return Err(MediaStoreError::InvalidHeader {
            reason: "flac header is truncated",
        });
    }
    let header = bytes[4];
    let size = (usize::from(bytes[5]) << 16) | (usize::from(bytes[6]) << 8) | usize::from(bytes[7]);
    if header & 0x7f != 0
        || size < 34
        || 8usize.checked_add(size).is_none_or(|end| end > bytes.len())
    {
        return Err(MediaStoreError::InvalidHeader {
            reason: "flac streaminfo block is invalid or extends past the data",
        });
    }
    Ok(SniffedMedia {
        kind: MediaKind::Audio,
        mime_type: "audio/flac",
        width: None,
        height: None,
    })
}

fn sniff_m4a(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    if bytes.len() < 12 {
        return Err(MediaStoreError::InvalidHeader {
            reason: "m4a header is truncated",
        });
    }
    let size =
        usize::try_from(be_u32(&bytes[..4])?).map_err(|_| MediaStoreError::InvalidHeader {
            reason: "m4a box size exceeds the platform size",
        })?;
    if size < 8 || size > bytes.len() || bytes[8..12] != *b"M4A " {
        return Err(MediaStoreError::InvalidHeader {
            reason: "m4a ftyp box is invalid or is not the M4A brand",
        });
    }
    Ok(SniffedMedia {
        kind: MediaKind::Audio,
        mime_type: "audio/mp4",
        width: None,
        height: None,
    })
}

fn sniff_mp3(bytes: &[u8]) -> Result<SniffedMedia, MediaStoreError> {
    let start = if bytes.starts_with(b"ID3") {
        if bytes.len() < 10 || bytes[3] == 0xff || bytes[3] & 0xe0 != 0 {
            return Err(MediaStoreError::InvalidHeader {
                reason: "id3 header is truncated or malformed",
            });
        }
        let size = (usize::from(bytes[6] & 0x7f) << 21)
            | (usize::from(bytes[7] & 0x7f) << 14)
            | (usize::from(bytes[8] & 0x7f) << 7)
            | usize::from(bytes[9] & 0x7f);
        10usize
            .checked_add(size)
            .filter(|end| *end <= bytes.len())
            .ok_or(MediaStoreError::InvalidHeader {
                reason: "id3 tag size overflows or extends past the data",
            })?
    } else {
        0
    };
    if !looks_like_mp3_frame(&bytes[start..]) {
        return Err(MediaStoreError::InvalidHeader {
            reason: "data does not start with an mp3 frame",
        });
    }
    Ok(SniffedMedia {
        kind: MediaKind::Audio,
        mime_type: "audio/mpeg",
        width: None,
        height: None,
    })
}

fn looks_like_mp3_frame(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|header| {
        header[0] == 0xff
            && header[1] & 0xe0 == 0xe0
            && header[1] & 0x06 != 0
            && header[2] & 0xf0 != 0
            && header[2] & 0xf0 != 0xf0
            && header[2] & 0x0c != 0x0c
    })
}

fn dimensions(
    width: u32,
    height: u32,
    mime_type: &'static str,
) -> Result<SniffedMedia, MediaStoreError> {
    if width == 0 || height == 0 {
        return Err(MediaStoreError::InvalidDimensions);
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(MediaStoreError::PixelLimitExceeded)?;
    if pixels > MAX_IMAGE_PIXELS {
        return Err(MediaStoreError::PixelLimitExceeded);
    }
    Ok(SniffedMedia {
        kind: MediaKind::Image,
        mime_type,
        width: Some(width),
        height: Some(height),
    })
}

fn riff_size(bytes: &[u8]) -> Result<usize, MediaStoreError> {
    let value = bytes.get(4..8).ok_or(MediaStoreError::InvalidHeader {
        reason: "riff header has no size field",
    })?;
    let size = usize::try_from(le_u32(value)?).map_err(|_| MediaStoreError::InvalidHeader {
        reason: "riff size exceeds the platform size",
    })?;
    Ok(size)
}

fn be_u16(bytes: &[u8]) -> Result<u16, MediaStoreError> {
    bytes
        .try_into()
        .map(u16::from_be_bytes)
        .map_err(|_| MediaStoreError::InvalidHeader {
            reason: "u16 field is truncated",
        })
}

fn le_u16(bytes: &[u8]) -> Result<u16, MediaStoreError> {
    bytes
        .try_into()
        .map(u16::from_le_bytes)
        .map_err(|_| MediaStoreError::InvalidHeader {
            reason: "u16 field is truncated",
        })
}

fn be_u32(bytes: &[u8]) -> Result<u32, MediaStoreError> {
    bytes
        .try_into()
        .map(u32::from_be_bytes)
        .map_err(|_| MediaStoreError::InvalidHeader {
            reason: "u32 field is truncated",
        })
}

fn le_u32(bytes: &[u8]) -> Result<u32, MediaStoreError> {
    bytes
        .try_into()
        .map(u32::from_le_bytes)
        .map_err(|_| MediaStoreError::InvalidHeader {
            reason: "u32 field is truncated",
        })
}

/// Streams backup media from `source` to its content-addressed object key
/// and installs it only when the written bytes hash to `content_hash`. An
/// object that is already installed must hash to the same content.
pub fn install_backup_media_object(
    root: impl AsRef<Path>,
    content_hash: &ContentHash,
    byte_size: u64,
    source: &mut impl Read,
) -> Result<(), MediaStoreError> {
    let _lifecycle = blob_lifecycle();
    let files = ConfinedInstallStore::open(root).map_err(MediaStoreError::File)?;
    if byte_size == 0 {
        return Err(MediaStoreError::EmptyInput);
    }
    if byte_size > MAX_MEDIA_BLOB_BYTES {
        return Err(MediaStoreError::InputTooLarge);
    }
    match files
        .prepare(
            restore_partial_key(content_hash)?,
            object_key(content_hash)?,
            byte_size,
        )
        .map_err(MediaStoreError::File)?
    {
        InstallPreparation::Installed(mut file) => {
            if file.len() != byte_size || hash_reader(&mut file)? != *content_hash {
                return Err(MediaStoreError::ObjectConflict);
            }
        }
        InstallPreparation::Resume(mut file) => {
            file.restart().map_err(MediaStoreError::File)?;
            let mut buffer = vec![0_u8; 1024 * 1024];
            loop {
                let read = source
                    .read(&mut buffer)
                    .map_err(|_| MediaStoreError::InputRead {
                        reason: "reading the backup media source failed",
                    })?;
                if read == 0 {
                    break;
                }
                file.append(&buffer[..read])
                    .map_err(MediaStoreError::File)?;
            }
            file.rewind().map_err(MediaStoreError::File)?;
            if hash_reader(&mut file)? != *content_hash {
                file.restart().map_err(MediaStoreError::File)?;
                return Err(MediaStoreError::ObjectConflict);
            }
            file.commit_new().map_err(MediaStoreError::File)?;
        }
    }
    Ok(())
}

fn content_hash(hash: Hash) -> ContentHash {
    // blake3's hex output is always a valid ContentHash.
    ContentHash::parse(hash.to_hex().to_string()).expect("blake3 hex has fixed length")
}

fn object_key(hash: &ContentHash) -> Result<ObjectKey, MediaStoreError> {
    ObjectKey::from_segments([
        "objects",
        &hash.as_str()[..2],
        &hash.as_str()[2..4],
        hash.as_str(),
    ])
    .map_err(MediaStoreError::File)
}

fn sync_partial_key(hash: &ContentHash) -> Result<ObjectKey, MediaStoreError> {
    ObjectKey::from_segments(["sync", &format!("{}.partial", hash.as_str())])
        .map_err(MediaStoreError::File)
}

fn restore_partial_key(hash: &ContentHash) -> Result<ObjectKey, MediaStoreError> {
    ObjectKey::from_segments(["restore", &format!("{}.partial", hash.as_str())])
        .map_err(MediaStoreError::File)
}

fn hash_reader(reader: &mut impl Read) -> Result<ContentHash, MediaStoreError> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|_| MediaStoreError::InputRead {
                reason: "reading the media object for hashing failed",
            })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(content_hash(hasher.finalize()))
}

fn mime_matches(declared: &str, detected: &str) -> bool {
    if detected == "text/plain" && declared.trim().eq_ignore_ascii_case("text/markdown") {
        return true;
    }
    let normalized = declared.trim();
    match detected {
        "image/jpeg" => {
            normalized.eq_ignore_ascii_case("image/jpeg")
                || normalized.eq_ignore_ascii_case("image/jpg")
        }
        "audio/wav" => matches!(
            normalized,
            value if value.eq_ignore_ascii_case("audio/wav")
                || value.eq_ignore_ascii_case("audio/x-wav")
                || value.eq_ignore_ascii_case("audio/wave")
        ),
        "audio/mpeg" => {
            normalized.eq_ignore_ascii_case("audio/mpeg")
                || normalized.eq_ignore_ascii_case("audio/mp3")
        }
        "audio/ogg" => {
            normalized.eq_ignore_ascii_case("audio/ogg")
                || normalized.eq_ignore_ascii_case("audio/vorbis")
        }
        "audio/flac" => {
            normalized.eq_ignore_ascii_case("audio/flac")
                || normalized.eq_ignore_ascii_case("audio/x-flac")
        }
        "audio/mp4" => matches!(
            normalized,
            value if value.eq_ignore_ascii_case("audio/mp4")
                || value.eq_ignore_ascii_case("audio/m4a")
                || value.eq_ignore_ascii_case("audio/x-m4a")
        ),
        _ => normalized.eq_ignore_ascii_case(detected),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs, sync::Mutex};

    use lettuce_platform::{DirectorySnapshot, FilesystemAuthority, ManagedRoot};
    use lettuce_types::{ContentHash, Page, PageRequest};

    use crate::{MediaAssetRepositoryError, MediaBlobRepositoryError};

    use super::*;

    #[derive(Default, Clone)]
    struct BlobMemory {
        values: std::sync::Arc<Mutex<BTreeMap<MediaBlobId, MediaBlob>>>,
    }

    impl MediaBlobRepository for BlobMemory {
        fn register(&self, blob: MediaBlob) -> Result<MediaBlob, MediaBlobRepositoryError> {
            if blob.state != BlobState::Staged {
                return Err(MediaBlobRepositoryError::InvalidState {
                    reason: "blob is not staged",
                });
            }
            let mut values = self
                .values
                .lock()
                .map_err(|_| MediaBlobRepositoryError::Storage {
                    reason: "blob store lock is poisoned",
                })?;
            if let Some(existing) = values
                .values()
                .find(|existing| existing.content_hash == blob.content_hash)
            {
                return Ok(existing.clone());
            }
            values.insert(blob.id, blob.clone());
            Ok(blob)
        }

        fn finalize_staged_to_ready(
            &self,
            id: MediaBlobId,
            updated_at: TimestampMillis,
        ) -> Result<MediaBlob, MediaBlobRepositoryError> {
            let mut values = self
                .values
                .lock()
                .map_err(|_| MediaBlobRepositoryError::Storage {
                    reason: "blob store lock is poisoned",
                })?;
            let blob = values
                .get_mut(&id)
                .ok_or(MediaBlobRepositoryError::NotFound)?;
            if blob.state == BlobState::Ready {
                return Ok(blob.clone());
            }
            if blob.state != BlobState::Staged {
                return Err(MediaBlobRepositoryError::InvalidState {
                    reason: "blob is not staged",
                });
            }
            blob.state = BlobState::Ready;
            blob.updated_at = updated_at;
            Ok(blob.clone())
        }

        fn restore_missing_to_ready(
            &self,
            id: MediaBlobId,
            updated_at: TimestampMillis,
        ) -> Result<MediaBlob, MediaBlobRepositoryError> {
            let mut values = self
                .values
                .lock()
                .map_err(|_| MediaBlobRepositoryError::Storage {
                    reason: "blob store lock is poisoned",
                })?;
            let blob = values
                .get_mut(&id)
                .ok_or(MediaBlobRepositoryError::NotFound)?;
            match blob.state {
                BlobState::Ready => {}
                BlobState::Missing => {
                    blob.state = BlobState::Ready;
                    blob.updated_at = updated_at;
                }
                _ => {
                    return Err(MediaBlobRepositoryError::InvalidState {
                        reason: "blob is neither missing nor ready",
                    });
                }
            }
            Ok(blob.clone())
        }

        fn get(&self, id: MediaBlobId) -> Result<Option<MediaBlob>, MediaBlobRepositoryError> {
            Ok(self
                .values
                .lock()
                .map_err(|_| MediaBlobRepositoryError::Storage {
                    reason: "blob store lock is poisoned",
                })?
                .get(&id)
                .cloned())
        }

        fn find_by_hash(
            &self,
            hash: &ContentHash,
        ) -> Result<Option<MediaBlob>, MediaBlobRepositoryError> {
            Ok(self
                .values
                .lock()
                .map_err(|_| MediaBlobRepositoryError::Storage {
                    reason: "blob store lock is poisoned",
                })?
                .values()
                .find(|blob| &blob.content_hash == hash)
                .cloned())
        }
    }

    #[derive(Default)]
    struct AssetMemory {
        values: Mutex<BTreeMap<AssetId, MediaAsset>>,
    }

    impl MediaAssetRepository for AssetMemory {
        fn create(&self, asset: MediaAsset) -> Result<MediaAsset, MediaAssetRepositoryError> {
            let mut values =
                self.values
                    .lock()
                    .map_err(|_| MediaAssetRepositoryError::Storage {
                        reason: "asset store lock is poisoned",
                    })?;
            if values.contains_key(&asset.id) {
                return Err(MediaAssetRepositoryError::AlreadyExists);
            }
            values.insert(asset.id, asset.clone());
            Ok(asset)
        }

        fn get(&self, id: AssetId) -> Result<Option<MediaAsset>, MediaAssetRepositoryError> {
            Ok(self
                .values
                .lock()
                .map_err(|_| MediaAssetRepositoryError::Storage {
                    reason: "asset store lock is poisoned",
                })?
                .get(&id)
                .cloned())
        }

        fn update_retention(
            &self,
            _id: AssetId,
            _expected_revision: Revision,
            _retention: RetentionClass,
            _updated_at: TimestampMillis,
        ) -> Result<MediaAsset, MediaAssetRepositoryError> {
            Err(MediaAssetRepositoryError::Storage {
                reason: "in-memory asset store does not support retention updates",
            })
        }

        fn list_library(
            &self,
            _request: PageRequest,
        ) -> Result<Page<MediaAsset>, MediaAssetRepositoryError> {
            Err(MediaAssetRepositoryError::Storage {
                reason: "in-memory asset store does not support library listing",
            })
        }
    }

    fn png_fixture() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&2_u32.to_be_bytes());
        bytes.extend_from_slice(&3_u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(b"payload");
        bytes
    }

    #[test]
    fn media_over_64_mib_is_ingested_and_restored_by_streaming() {
        let root = std::env::temp_dir().join(format!("lettuce-media-{}", AssetId::new()));
        let snapshot = DirectorySnapshot::new(&root).expect("snapshot");
        let authority = FilesystemAuthority::new(&snapshot).expect("authority");
        let store = LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            BlobMemory::default(),
            AssetMemory::default(),
        );
        let mut input = png_fixture();
        input.resize(65 * 1024 * 1024, 0);
        let ingested = store
            .ingest(
                input.as_slice(),
                IngestRequest::new(
                    AssetKind::OtherImage,
                    AssetOrigin::Upload,
                    RetentionClass::Library,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("ingest over 64 MiB");
        assert_eq!(ingested.blob.byte_size, input.len() as u64);

        let restore_root =
            std::env::temp_dir().join(format!("lettuce-media-restore-{}", AssetId::new()));
        let hash = content_hash(blake3::hash(&input));
        install_backup_media_object(
            &restore_root,
            &hash,
            input.len() as u64,
            &mut input.as_slice(),
        )
        .expect("streamed restore over 64 MiB");
        let installed = std::fs::metadata(
            restore_root
                .join("objects")
                .join(&hash.as_str()[..2])
                .join(&hash.as_str()[2..4])
                .join(hash.as_str()),
        )
        .expect("installed object");
        assert_eq!(installed.len(), input.len() as u64);
        let mut tampered = input.clone();
        tampered[100] ^= 1;
        let other = content_hash(blake3::hash(b"other"));
        assert_eq!(
            install_backup_media_object(
                &restore_root,
                &other,
                tampered.len() as u64,
                &mut tampered.as_slice(),
            ),
            Err(MediaStoreError::ObjectConflict)
        );
        std::fs::remove_dir_all(root).expect("remove fixture");
        std::fs::remove_dir_all(restore_root).expect("remove restore fixture");
    }

    #[test]
    fn orphan_sweep_processes_every_object_in_a_large_hash_bucket() {
        let root =
            std::env::temp_dir().join(format!("lettuce-media-large-bucket-{}", AssetId::new()));
        let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
            .expect("authority");
        let store = LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write"),
            BlobMemory::default(),
            AssetMemory::default(),
        );
        let bucket = root.join("platform-v2/media-blobs/objects/00/00");
        std::fs::create_dir_all(&bucket).expect("bucket");
        for index in 0..1025 {
            std::fs::write(bucket.join(format!("0000{index:060x}")), b"orphan").expect("orphan");
        }
        let swept = store
            .sweep_orphan_objects(|_| Ok(false))
            .expect("uncapped sweep");
        assert_eq!(swept.removed, 1025);
        assert_eq!(swept.freed_bytes, 1025 * 6);
        assert_eq!(swept.failed, 0);
        assert_eq!(std::fs::read_dir(&bucket).expect("bucket").count(), 0);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn local_store_ingests_deduplicates_and_opens_ready_content() {
        let root = std::env::temp_dir().join(format!("lettuce-media-{}", AssetId::new()));
        let snapshot = DirectorySnapshot::new(&root).expect("snapshot");
        let authority = FilesystemAuthority::new(&snapshot).expect("authority");
        let files = authority.managed_files();
        let read = authority
            .read_capability(ManagedRoot::MediaBlobs)
            .expect("read capability");
        let write = authority
            .write_capability(ManagedRoot::MediaBlobs)
            .expect("write capability");
        let store = LocalMediaBlobStore::new(
            files,
            read,
            write,
            BlobMemory::default(),
            AssetMemory::default(),
        );
        let input = png_fixture();
        let first = store
            .ingest(
                input.as_slice(),
                IngestRequest::new(
                    AssetKind::OtherImage,
                    AssetOrigin::Upload,
                    RetentionClass::Library,
                    AssetProvenanceV1::default(),
                )
                .with_declared_mime_type("image/png"),
            )
            .expect("first ingest");
        let second = store
            .ingest(
                input.as_slice(),
                IngestRequest::new(
                    AssetKind::Illustration,
                    AssetOrigin::Import,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("deduplicated ingest");
        assert_eq!(first.blob.id, second.blob.id);
        assert_ne!(first.asset.id, second.asset.id);
        let mut opened = store.open_ready(first.asset.id).expect("open ready");
        let mut read_back = Vec::new();
        opened.reader.read_to_end(&mut read_back).expect("read");
        assert_eq!(read_back, input);
        for (bytes, mime) in [
            (b"%PDF-1.7\nsource".as_slice(), "application/pdf"),
            ("# World 🌍\nSource notes".as_bytes(), "text/markdown"),
        ] {
            let request = IngestRequest::new(
                AssetKind::SourceDocument,
                AssetOrigin::Upload,
                RetentionClass::Library,
                AssetProvenanceV1::default(),
            )
            .with_declared_mime_type(mime);
            let document = store
                .ingest(bytes, request.clone())
                .expect("source document");
            assert_eq!(document.blob.kind, MediaKind::Document);
            let duplicate = store.ingest(bytes, request).expect("deduplicated source");
            assert_eq!(document.blob.id, duplicate.blob.id);
            let mut source = store
                .open_ready(document.asset.id)
                .expect("protected document reader");
            let mut content = Vec::new();
            source
                .reader
                .read_to_end(&mut content)
                .expect("document bytes");
            assert_eq!(content, bytes);
        }
        for bytes in [b"%PDF-x.y".as_slice(), &[0xff]] {
            assert!(
                store
                    .ingest(
                        bytes,
                        IngestRequest::new(
                            AssetKind::SourceDocument,
                            AssetOrigin::Upload,
                            RetentionClass::Library,
                            AssetProvenanceV1::default(),
                        )
                    )
                    .is_err()
            );
        }
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn released_bytes_are_deleted_and_restored_by_a_later_ingest() {
        let root = std::env::temp_dir().join(format!("lettuce-media-{}", AssetId::new()));
        let snapshot = DirectorySnapshot::new(&root).expect("snapshot");
        let authority = FilesystemAuthority::new(&snapshot).expect("authority");
        let blobs = BlobMemory::default();
        let store = LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            blobs.clone(),
            AssetMemory::default(),
        );
        let input = png_fixture();
        let request = || {
            IngestRequest::new(
                AssetKind::OtherImage,
                AssetOrigin::Upload,
                RetentionClass::Persistent,
                AssetProvenanceV1::default(),
            )
        };
        let first = store
            .ingest(input.as_slice(), request())
            .expect("first ingest");
        assert_eq!(store.release_blob(first.blob.id, |_| Ok(false)), Ok(None));
        assert!(store.open_ready(first.asset.id).is_ok());
        let released = store.release_blob(first.blob.id, |blob| {
            let mut values = blobs.values.lock().expect("blobs");
            let stored = values.get_mut(&blob.id).expect("blob");
            stored.state = BlobState::Missing;
            Ok(true)
        });
        assert_eq!(released, Ok(Some(input.len() as u64)));
        assert!(matches!(
            store.open_ready(first.asset.id),
            Err(MediaStoreError::NotReady)
        ));
        assert_eq!(
            store.release_blob(first.blob.id, |_| panic!("not ready")),
            Ok(None)
        );
        let again = store
            .ingest(input.as_slice(), request())
            .expect("ingest restores the blob");
        assert_eq!(again.blob.id, first.blob.id);
        assert_eq!(again.blob.state, BlobState::Ready);
        let mut opened = store.open_ready(first.asset.id).expect("restored bytes");
        let mut read_back = Vec::new();
        opened.reader.read_to_end(&mut read_back).expect("read");
        assert_eq!(read_back, input);
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn released_and_orphaned_objects_go_and_nothing_outside_the_object_tree_is_touched() {
        let root = std::env::temp_dir().join(format!("lettuce-media-{}", AssetId::new()));
        let snapshot = DirectorySnapshot::new(&root).expect("snapshot");
        let authority = FilesystemAuthority::new(&snapshot).expect("authority");
        let store = LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            BlobMemory::default(),
            AssetMemory::default(),
        );
        let request = || {
            IngestRequest::new(
                AssetKind::OtherImage,
                AssetOrigin::Upload,
                RetentionClass::Persistent,
                AssetProvenanceV1::default(),
            )
        };
        let kept = store
            .ingest(png_fixture().as_slice(), request())
            .expect("kept ingest");
        let mut other = png_fixture();
        other.extend_from_slice(b"released");
        let released = store
            .ingest(other.as_slice(), request())
            .expect("released ingest");
        let mut third = png_fixture();
        third.extend_from_slice(b"orphan");
        let orphan = store
            .ingest(third.as_slice(), request())
            .expect("orphan ingest");
        let media_root = root.join("platform-v2").join("media-blobs");
        let object_path = |hash: &ContentHash| {
            media_root
                .join("objects")
                .join(&hash.as_str()[..2])
                .join(&hash.as_str()[2..4])
                .join(hash.as_str())
        };
        let stray_hash = "ab".repeat(32);
        let misplaced = media_root.join("objects").join("zz");
        fs::create_dir_all(&misplaced).expect("misplaced dir");
        fs::write(misplaced.join(&stray_hash), b"x").expect("misplaced file");
        let named_oddly = object_path(&kept.blob.content_hash).with_file_name("notes.txt");
        fs::write(&named_oddly, b"x").expect("odd file");
        fs::create_dir_all(media_root.join("sync")).expect("sync dir");
        let partial = media_root
            .join("sync")
            .join(format!("{stray_hash}.partial"));
        fs::write(&partial, b"x").expect("partial");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).expect("outside dir");
        let outside_file = outside.join(orphan.blob.content_hash.as_str());
        fs::write(&outside_file, b"x").expect("outside file");

        let removal = store
            .remove_released_objects(|| {
                Ok(vec![ReleasedMediaObject {
                    content_hash: released.blob.content_hash.clone(),
                    byte_size: released.blob.byte_size,
                }])
            })
            .expect("remove released");
        assert_eq!(
            removal,
            MediaObjectRemoval {
                removed: 1,
                freed_bytes: other.len() as u64,
                failed: 0,
                deferred: 0,
            }
        );
        assert!(!object_path(&released.blob.content_hash).exists());

        let orphan_hash = orphan.blob.content_hash.clone();
        let swept = store
            .sweep_orphan_objects(|hash| Ok(*hash != orphan_hash))
            .expect("sweep");
        assert_eq!(
            swept,
            MediaObjectRemoval {
                removed: 1,
                freed_bytes: third.len() as u64,
                failed: 0,
                deferred: 0,
            }
        );
        assert!(!object_path(&orphan.blob.content_hash).exists());
        assert!(object_path(&kept.blob.content_hash).exists());
        assert!(misplaced.join(&stray_hash).exists());
        assert!(named_oddly.exists());
        assert!(partial.exists());
        assert!(outside_file.exists());
        assert_eq!(
            store
                .sweep_orphan_objects(|_| Ok(false))
                .map(|swept| swept.removed),
            Ok(1),
            "only content-addressed objects are ever swept"
        );
        assert!(misplaced.join(&stray_hash).exists());
        assert!(named_oddly.exists());
        assert!(partial.exists());
        assert!(outside_file.exists());
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn pinned_objects_are_neither_released_nor_swept() {
        let root = std::env::temp_dir().join(format!("lettuce-media-{}", AssetId::new()));
        let snapshot = DirectorySnapshot::new(&root).expect("snapshot");
        let authority = FilesystemAuthority::new(&snapshot).expect("authority");
        let store = LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            BlobMemory::default(),
            AssetMemory::default(),
        );
        let mut bytes = png_fixture();
        bytes.extend_from_slice(b"pinned");
        let pinned = store
            .ingest(
                bytes.as_slice(),
                IngestRequest::new(
                    AssetKind::OtherImage,
                    AssetOrigin::Upload,
                    RetentionClass::Persistent,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("ingest");
        let hash = pinned.blob.content_hash.clone();
        let ((), pin) =
            pin_media_objects(|| Ok::<_, MediaStoreError>(((), vec![hash.clone()]))).expect("pin");
        let removal = store
            .remove_released_objects(|| {
                Ok(vec![ReleasedMediaObject {
                    content_hash: hash.clone(),
                    byte_size: bytes.len() as u64,
                }])
            })
            .expect("release");
        assert_eq!((removal.removed, removal.deferred), (0, 1));
        assert_eq!(
            store
                .sweep_orphan_objects(|_| Ok(false))
                .map(|swept| swept.removed),
            Ok(0)
        );
        drop(pin);
        assert_eq!(
            store
                .sweep_orphan_objects(|_| Ok(false))
                .map(|swept| swept.removed),
            Ok(1)
        );
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn preassigned_asset_id_replays_only_matching_content_and_metadata() {
        let root = std::env::temp_dir().join(format!("lettuce-media-{}", AssetId::new()));
        let snapshot = DirectorySnapshot::new(&root).expect("snapshot");
        let authority = FilesystemAuthority::new(&snapshot).expect("authority");
        let store = LocalMediaBlobStore::new(
            authority.managed_files(),
            authority
                .read_capability(ManagedRoot::MediaBlobs)
                .expect("read capability"),
            authority
                .write_capability(ManagedRoot::MediaBlobs)
                .expect("write capability"),
            BlobMemory::default(),
            AssetMemory::default(),
        );
        let asset_id = AssetId::new();
        let input = png_fixture();
        let request = IngestRequest::new(
            AssetKind::OtherImage,
            AssetOrigin::Legacy,
            RetentionClass::Persistent,
            AssetProvenanceV1 {
                source_label: Some("Legacy import".to_owned()),
                imported_format: Some("lettuceai-v92".to_owned()),
                ..AssetProvenanceV1::default()
            },
        );
        let first = store
            .ingest_with_id(asset_id, input.as_slice(), request.clone())
            .expect("first ingest");
        let replay = store
            .ingest_with_id(asset_id, input.as_slice(), request.clone())
            .expect("replay ingest");
        assert_eq!(replay, first);

        let mut changed = input;
        changed.push(1);
        assert!(matches!(
            store.ingest_with_id(asset_id, changed.as_slice(), request),
            Err(MediaStoreError::CatalogFailure { .. })
        ));
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn same_size_conflicting_object_is_rejected_by_content_hash() {
        let root = std::env::temp_dir().join(format!("lettuce-media-{}", AssetId::new()));
        let snapshot = DirectorySnapshot::new(&root).expect("snapshot");
        let authority = FilesystemAuthority::new(&snapshot).expect("authority");
        let files = authority.managed_files();
        let read = authority
            .read_capability(ManagedRoot::MediaBlobs)
            .expect("read capability");
        let write = authority
            .write_capability(ManagedRoot::MediaBlobs)
            .expect("write capability");
        let store = LocalMediaBlobStore::new(
            files.clone(),
            read,
            write.clone(),
            BlobMemory::default(),
            AssetMemory::default(),
        );
        let input = png_fixture();
        let first = store
            .ingest(
                input.as_slice(),
                IngestRequest::new(
                    AssetKind::OtherImage,
                    AssetOrigin::Upload,
                    RetentionClass::Library,
                    AssetProvenanceV1::default(),
                ),
            )
            .expect("first ingest");
        let key = object_key(&first.blob.content_hash).expect("object key");
        let mut tampered = input.clone();
        let last = tampered.last_mut().expect("fixture bytes");
        *last ^= 1;
        files
            .write_atomic(&write, key, &tampered)
            .expect("tamper object");
        assert_eq!(
            store
                .ingest(
                    input.as_slice(),
                    IngestRequest::new(
                        AssetKind::OtherImage,
                        AssetOrigin::Upload,
                        RetentionClass::Library,
                        AssetProvenanceV1::default(),
                    ),
                )
                .expect_err("same-size wrong hash must fail"),
            MediaStoreError::ObjectConflict
        );
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn header_sniffing_rejects_kind_and_mime_mismatches() {
        let image = png_fixture();
        assert_eq!(sniff(&image).expect("sniff").width, Some(2));
        assert!(matches!(
            sniff(&image),
            Ok(SniffedMedia {
                kind: MediaKind::Image,
                mime_type: "image/png",
                ..
            })
        ));
        assert!(mime_matches("image/png", "image/png"));
        assert!(!mime_matches("audio/mpeg", "image/png"));
        assert!(matches!(
            sniff(&image[..8]),
            Err(MediaStoreError::InvalidHeader { .. })
        ));
    }

    #[test]
    fn commit_parent_sync_accepts_available_statuses_only() {
        assert!(require_available_parent(ParentSyncStatus::Synced).is_ok());
        assert!(require_available_parent(ParentSyncStatus::Unsupported).is_ok());
        assert_eq!(
            require_available_parent(ParentSyncStatus::Failed),
            Err(MediaStoreError::CommitSyncFailed)
        );
    }
}
