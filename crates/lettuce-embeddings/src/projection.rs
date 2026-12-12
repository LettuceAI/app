use lettuce_types::{
    ConversationBranchId, ConversationId, MemoryId, MemorySpaceId, MemorySummaryUnitId,
    TimestampMillis,
};

use crate::{EmbeddingDimensions, EmbeddingVector};

const MAX_SOURCE_REVISION_BYTES: usize = 128;
const MAX_SOURCE_TEXT_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;

#[derive(Debug, Clone, PartialEq)]
pub struct MemoryEmbeddingProjection {
    pub space_id: MemorySpaceId,
    pub memory_id: MemoryId,
    pub source_text: String,
    pub vector: EmbeddingVector,
    pub dimensions: EmbeddingDimensions,
    pub updated_at: TimestampMillis,
}

impl MemoryEmbeddingProjection {
    pub fn validate(&self) -> Result<(), EmbeddingProjectionError> {
        validate_identity(&self.source_text, &self.vector.source_revision)?;
        if self.vector.values.len() != self.dimensions.get() {
            return Err(EmbeddingProjectionError::InvalidVector {
                reason: "vector length differs from the projection dimensions",
            });
        }
        if self.vector.values.iter().any(|value| !value.is_finite()) {
            return Err(EmbeddingProjectionError::InvalidVector {
                reason: "vector contains a value that is not finite",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEmbeddingRepair {
    pub space_id: MemorySpaceId,
    pub memory_id: MemoryId,
    pub source_text: String,
    pub source_revision: String,
    pub dimensions: EmbeddingDimensions,
    pub updated_at: TimestampMillis,
}

impl MemoryEmbeddingRepair {
    pub fn validate(&self) -> Result<(), EmbeddingProjectionError> {
        validate_identity(&self.source_text, &self.source_revision)
    }
}

fn validate_identity(
    source_text: &str,
    source_revision: &str,
) -> Result<(), EmbeddingProjectionError> {
    if source_text.trim().is_empty() {
        return Err(EmbeddingProjectionError::InvalidSourceText {
            reason: "source text is blank",
        });
    }
    if source_text.len() > MAX_SOURCE_TEXT_BYTES {
        return Err(EmbeddingProjectionError::InvalidSourceText {
            reason: "source text exceeds the size limit",
        });
    }
    if source_revision.trim().is_empty() {
        return Err(EmbeddingProjectionError::InvalidSourceRevision {
            reason: "source revision is blank",
        });
    }
    if source_revision.len() > MAX_SOURCE_REVISION_BYTES {
        return Err(EmbeddingProjectionError::InvalidSourceRevision {
            reason: "source revision exceeds the size limit",
        });
    }
    Ok(())
}

pub trait MemoryEmbeddingRepository: Send + Sync {
    fn list_ready(
        &self,
        space_id: MemorySpaceId,
        source_revision: &str,
        dimensions: EmbeddingDimensions,
    ) -> Result<Vec<MemoryEmbeddingProjection>, EmbeddingProjectionError>;

    /// Live memories whose vector is missing or repair needed.
    fn list_repairs(
        &self,
        space_id: MemorySpaceId,
        source_revision: &str,
        dimensions: EmbeddingDimensions,
    ) -> Result<Vec<MemoryEmbeddingRepair>, EmbeddingProjectionError>;

    /// Stores a vector only while its memory still has exactly the embedded
    /// text; otherwise nothing is written and the write is `Superseded`.
    fn put_ready(
        &self,
        projection: MemoryEmbeddingProjection,
    ) -> Result<ProjectionWrite, EmbeddingProjectionError>;

    /// `put_ready` for a re-embedded memory that also stores the memory's
    /// recounted tokens under the same text check.
    fn put_reembedded(
        &self,
        projection: MemoryEmbeddingProjection,
        token_count: u32,
    ) -> Result<ProjectionWrite, EmbeddingProjectionError>;

    fn mark_repair_needed(
        &self,
        repair: MemoryEmbeddingRepair,
    ) -> Result<(), EmbeddingProjectionError>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct SummaryUnitVectors {
    pub unit_id: MemorySummaryUnitId,
    /// Index 0 is the whole unit text, then one vector per sentence chunk.
    pub vectors: Vec<EmbeddingVector>,
}

pub trait SummaryUnitEmbeddingRepository: Send + Sync {
    /// Every stored unit vector set in the scope for this model and size.
    fn list_summary_unit_vectors(
        &self,
        space_id: MemorySpaceId,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        source_revision: &str,
        dimensions: EmbeddingDimensions,
    ) -> Result<Vec<SummaryUnitVectors>, EmbeddingProjectionError>;

    /// Replaces all vectors of `unit_id` (every revision and size) with
    /// `vectors` in one transaction.
    fn put_summary_unit_vectors(
        &self,
        unit_id: MemorySummaryUnitId,
        source_revision: &str,
        dimensions: EmbeddingDimensions,
        vectors: &[EmbeddingVector],
        at: TimestampMillis,
    ) -> Result<(), EmbeddingProjectionError>;
}

/// Whether a vector was stored, or its memory's text changed after it was
/// embedded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionWrite {
    Stored,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EmbeddingProjectionError {
    #[error("embedding projection source text is invalid: {reason}")]
    InvalidSourceText { reason: &'static str },
    #[error("embedding projection source revision is invalid: {reason}")]
    InvalidSourceRevision { reason: &'static str },
    #[error("embedding projection vector is invalid: {reason}")]
    InvalidVector { reason: &'static str },
    #[error("embedding projection repository failed: {0}")]
    Repository(String),
}

#[cfg(test)]
mod tests {
    use lettuce_types::{MemoryId, MemorySpaceId, TimestampMillis};

    use super::{EmbeddingProjectionError, MemoryEmbeddingProjection};
    use crate::{EmbeddingDimensions, EmbeddingVector};

    #[test]
    fn projection_requires_the_declared_finite_dimensions() {
        let projection = MemoryEmbeddingProjection {
            space_id: MemorySpaceId::new(),
            memory_id: MemoryId::new(),
            source_text: "memory".to_owned(),
            vector: EmbeddingVector {
                source_revision: "v4".to_owned(),
                values: vec![0.0; 64],
            },
            dimensions: EmbeddingDimensions::D128,
            updated_at: TimestampMillis::new(1),
        };
        assert!(matches!(
            projection.validate(),
            Err(EmbeddingProjectionError::InvalidVector { .. })
        ));
    }
}
