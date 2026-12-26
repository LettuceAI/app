//! Logical media identities and content-addressed blob metadata.
//!
//! This crate exposes IDs and validated metadata only. Ingestion, decoding,
//! native paths, filesystem access, derivatives, serving and garbage
//! collection belong to later adapter/use-case slices.

#![deny(unsafe_op_in_unsafe_fn)]

mod asset;
mod blob;
mod library;
mod local;
mod removed;
mod repository;

pub use asset::{
    ASSET_PROVENANCE_FORMAT_VERSION, AssetKind, AssetOrigin, AssetProvenanceError,
    AssetProvenanceV1, AssetReference, AssetReferenceReader, AssetReferenceReaderError,
    AssetRetainer, AssetRetentionReader, MediaAsset, MediaAssetMutationError,
    MediaAssetValidationError, RetentionClass,
};
pub use blob::{
    BlobState, MediaBlob, MediaBlobRepository, MediaBlobRepositoryError, MediaBlobValidationError,
    MediaKind,
};
pub use library::{
    MediaLibraryEntry, MediaLibraryError, MediaLibraryRepository, MediaReference,
    MediaReferenceKind,
};
pub use local::{
    IngestRequest, IngestedMedia, LocalMediaBlobStore, LocalSyncMediaStore, MAX_MEDIA_BLOB_BYTES,
    MAX_SYNC_MEDIA_CHUNK_BYTES, MediaObjectPin, MediaObjectRemoval, MediaStoreError,
    OpenedMediaAsset, ReleasedMediaObject, SyncMediaAsset, install_backup_media_object,
    pin_media_objects, sniff_media_kind,
};
pub use removed::{REMOVED_IMAGE_HASH, is_removed_image};
pub use repository::{MediaAssetRepository, MediaAssetRepositoryError};
