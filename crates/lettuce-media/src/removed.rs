//! The picture that takes the place of a deleted image something still names.

use lettuce_types::ContentHash;

use crate::{
    AssetKind, AssetOrigin, AssetProvenanceV1, BlobState, IngestRequest, LocalMediaBlobStore,
    MediaAssetRepository, MediaBlobRepository, MediaStoreError, RetentionClass,
};

const REMOVED_IMAGE: &[u8] = include_bytes!("removed_image.png");
pub const REMOVED_IMAGE_HASH: &str =
    "5a4b80f6b6b0a047b38e500b0670c76ad719a112ece351352c4ba793b9bc8501";

#[must_use]
pub fn is_removed_image(hash: &ContentHash) -> bool {
    hash.as_str() == REMOVED_IMAGE_HASH
}

impl<BR, AR> LocalMediaBlobStore<BR, AR>
where
    BR: MediaBlobRepository,
    AR: MediaAssetRepository,
{
    /// Makes the stand-in's blob ready, without an asset of its own.
    pub fn store_removed_image(&self) -> Result<(), MediaStoreError> {
        let catalog = |reason| MediaStoreError::CatalogFailure { reason };
        self.ingest_with_commit(
            REMOVED_IMAGE,
            IngestRequest::new(
                AssetKind::OtherImage,
                AssetOrigin::Generated,
                RetentionClass::Persistent,
                AssetProvenanceV1::default(),
            ),
            |upload| {
                let blobs = self.repositories().0;
                let now = upload.blob.updated_at;
                let mut staged = upload.blob;
                staged.state = BlobState::Staged;
                let blob = blobs
                    .register(staged)
                    .map_err(|_| catalog("registering the removed image failed"))?;
                match blob.state {
                    BlobState::Ready => Ok(()),
                    BlobState::Staged => blobs
                        .finalize_staged_to_ready(blob.id, now)
                        .map(|_| ())
                        .map_err(|_| catalog("finalizing the removed image failed")),
                    BlobState::Missing => blobs
                        .restore_missing_to_ready(blob.id, now)
                        .map(|_| ())
                        .map_err(|_| catalog("restoring the removed image failed")),
                    BlobState::Quarantined => Err(catalog("the removed image is quarantined")),
                }
            },
        )?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_names_the_embedded_picture() {
        assert_eq!(
            blake3::hash(REMOVED_IMAGE).to_hex().as_str(),
            REMOVED_IMAGE_HASH
        );
    }
}
