pub use lettuce_media::SyncMediaAsset as CanonicalMediaAsset;
use lettuce_types::{AssetId, ContentHash, OperationId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CanonicalPayload, ChangeOperation, NewCanonicalChange, SyncChangeError, SyncEntity};

pub const MEDIA_ASSET_SYNC_SCHEMA: &str = "media.asset";
pub const MEDIA_ASSET_SYNC_VERSION: u32 = 1;
pub const MAX_SYNC_MEDIA_ASSETS: usize = 256;
pub const MAX_SYNC_BLOB_CHUNK_BYTES: usize = 1024 * 1024;

const MEDIA_OPERATION_NAMESPACE: Uuid = Uuid::from_u128(0x3e934fc4_8568_56ee_b508_470b653b7542);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBlobChunk {
    pub content_hash: ContentHash,
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub complete: bool,
}

impl SyncBlobChunk {
    pub fn validate(
        &self,
        expected_hash: &ContentHash,
        expected_offset: u64,
    ) -> Result<(), MediaSyncError> {
        if &self.content_hash != expected_hash
            || self.offset != expected_offset
            || self.bytes.len() > MAX_SYNC_BLOB_CHUNK_BYTES
            || (self.bytes.is_empty() && !self.complete)
        {
            return Err(MediaSyncError::InvalidChunk {
                reason: "chunk offset, size or completion flag is inconsistent",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MediaSyncError {
    #[error("sync media asset is invalid: {reason}")]
    InvalidAsset { reason: &'static str },
    #[error("sync media exceeds its limit: {reason}")]
    LimitExceeded { reason: &'static str },
    #[error("sync media chunk is invalid: {reason}")]
    InvalidChunk { reason: &'static str },
    #[error("sync media payload could not be encoded: {reason}")]
    Encoding { reason: &'static str },
    #[error("sync media storage failed: {reason}")]
    Storage { reason: &'static str },
}

/// Media assets deferred incoming changes wait for; their blobs are fetched
/// from the connected peer by content hash, in stable asset-id pages.
pub trait MediaSyncRepository: Send + Sync {
    fn pending_media(
        &self,
        after: Option<AssetId>,
    ) -> Result<Vec<CanonicalMediaAsset>, MediaSyncError>;

    /// Records an image no peer could send, so what uses it arrives without
    /// it. The image stays pending and is asked for again in later sessions.
    fn keep_unavailable_image(&self, asset: &CanonicalMediaAsset) -> Result<(), MediaSyncError>;

    /// Settles deferred changes again once media arrived.
    fn retry_deferred_changes(
        &self,
        now: lettuce_types::TimestampMillis,
    ) -> Result<usize, MediaSyncError>;
}

pub fn canonical_media_asset_payload(
    value: &CanonicalMediaAsset,
) -> Result<CanonicalPayload, MediaSyncError> {
    value.validate().map_err(|_| MediaSyncError::InvalidAsset {
        reason: "media asset failed validation",
    })?;
    let bytes = serde_json::to_vec(value).map_err(|_| MediaSyncError::Encoding {
        reason: "media asset could not be serialized",
    })?;
    CanonicalPayload::new(MEDIA_ASSET_SYNC_SCHEMA, MEDIA_ASSET_SYNC_VERSION, bytes).map_err(
        |_: SyncChangeError| MediaSyncError::InvalidAsset {
            reason: "media asset payload was rejected by the canonical payload constructor",
        },
    )
}

pub fn media_asset_sync_entity(id: AssetId) -> Result<SyncEntity, MediaSyncError> {
    SyncEntity::new("media_asset", id.to_string()).map_err(|_| MediaSyncError::InvalidAsset {
        reason: "media asset id is not a valid sync entity id",
    })
}

pub fn media_asset_insert_change(
    value: &CanonicalMediaAsset,
) -> Result<NewCanonicalChange, MediaSyncError> {
    NewCanonicalChange::new(
        media_asset_sync_entity(value.asset.id)?,
        ChangeOperation::Insert,
        None,
        Some(canonical_media_asset_payload(value)?),
    )
    .map_err(|_| MediaSyncError::InvalidAsset {
        reason: "media asset change was rejected by the change constructor",
    })
}

#[must_use]
pub fn media_asset_create_operation(id: AssetId) -> OperationId {
    OperationId::from_uuid(Uuid::new_v5(
        &MEDIA_OPERATION_NAMESPACE,
        format!("create\0{id}").as_bytes(),
    ))
}

#[cfg(test)]
mod tests {
    use lettuce_media::{
        AssetKind, AssetOrigin, AssetProvenanceV1, BlobState, MediaAsset, MediaBlob, MediaKind,
        RetentionClass,
    };
    use lettuce_types::{MediaBlobId, Revision, TimestampMillis};

    use super::*;

    fn snapshot() -> CanonicalMediaAsset {
        let blob_id = MediaBlobId::new();
        CanonicalMediaAsset {
            asset: MediaAsset {
                id: AssetId::new(),
                blob_id,
                kind: AssetKind::AvatarOriginal,
                origin: AssetOrigin::Upload,
                retention: RetentionClass::Persistent,
                provenance: AssetProvenanceV1::default(),
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            blob: MediaBlob {
                id: blob_id,
                content_hash: ContentHash::parse("ab".repeat(32)).expect("hash"),
                kind: MediaKind::Image,
                mime_type: "image/png".into(),
                byte_size: 10,
                width: Some(1),
                height: Some(1),
                duration_ms: None,
                validation_version: 1,
                state: BlobState::Ready,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
        }
    }

    #[test]
    fn media_payload_is_canonical() {
        let value = snapshot();
        let payload = canonical_media_asset_payload(&value).expect("payload");
        assert_eq!(payload.schema(), MEDIA_ASSET_SYNC_SCHEMA);
        assert_eq!(
            serde_json::from_slice::<CanonicalMediaAsset>(payload.bytes()).expect("decode"),
            value
        );
    }
}
