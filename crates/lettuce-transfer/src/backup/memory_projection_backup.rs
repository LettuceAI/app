use std::collections::BTreeSet;

use lettuce_types::{MemoryId, MemorySpaceId, TimestampMillis};
use serde::{Deserialize, Serialize};

pub const MEMORY_PROJECTION_BACKUP_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryProjectionBackup {
    pub version: u32,
    pub projections: Vec<BackupMemoryProjection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupMemoryProjection {
    pub space_id: MemorySpaceId,
    pub memory_id: MemoryId,
    pub source_revision: String,
    pub dimensions: u16,
    pub source_text: String,
    pub state: BackupMemoryProjectionState,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status", deny_unknown_fields)]
pub enum BackupMemoryProjectionState {
    Ready { vector_le_hex: String },
    RepairNeeded,
}

impl MemoryProjectionBackup {
    pub fn canonicalize_and_validate(
        &mut self,
        memory: &crate::MemoryBackup,
    ) -> Result<(), MemoryProjectionBackupError> {
        if self.version != MEMORY_PROJECTION_BACKUP_VERSION {
            return Err(MemoryProjectionBackupError::InvalidData {
                reason: "backup version is not the supported version",
            });
        }
        self.projections.sort_by(|left, right| {
            (
                left.space_id,
                left.memory_id,
                left.source_revision.as_str(),
                left.dimensions,
            )
                .cmp(&(
                    right.space_id,
                    right.memory_id,
                    right.source_revision.as_str(),
                    right.dimensions,
                ))
        });
        let spaces = memory
            .spaces
            .iter()
            .map(|space| space.snapshot.id)
            .chain(memory.unbound_pools.iter().map(|space| space.id))
            .collect::<BTreeSet<_>>();
        let mut identities = BTreeSet::new();
        for projection in &self.projections {
            let identity = (
                projection.space_id,
                projection.memory_id,
                projection.source_revision.as_str(),
                projection.dimensions,
            );
            let reason = if !spaces.contains(&projection.space_id) {
                "projection belongs to an unknown memory space"
            } else if !identities.insert(identity) {
                "projection is a duplicate"
            } else if projection.source_revision.trim().is_empty()
                || projection.source_revision.len() > 128
            {
                "projection has a blank or oversized model revision"
            } else if projection.source_text.trim().is_empty()
                || projection.source_text.len() > lettuce_memory::MAX_MEMORY_TEXT_BYTES
            {
                "projection has a blank or oversized source text"
            } else if !lettuce_memory::MEMORY_EMBEDDING_DIMENSIONS.contains(&projection.dimensions)
            {
                "projection has unsupported dimensions"
            } else if !valid_state(projection) {
                "projection has an invalid vector"
            } else {
                continue;
            };
            return Err(MemoryProjectionBackupError::InvalidData { reason });
        }
        Ok(())
    }
}

fn valid_state(projection: &BackupMemoryProjection) -> bool {
    match &projection.state {
        BackupMemoryProjectionState::Ready { vector_le_hex } => {
            vector_le_hex.len() == usize::from(projection.dimensions) * 8
                && vector_le_hex
                    .as_bytes()
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .all(|chunk| {
                        let Ok(chunk) = std::str::from_utf8(chunk) else {
                            return false;
                        };
                        let Ok(bits) = u32::from_str_radix(chunk, 16) else {
                            return false;
                        };
                        f32::from_le_bytes(bits.to_be_bytes()).is_finite()
                    })
        }
        BackupMemoryProjectionState::RepairNeeded => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MemoryProjectionBackupError {
    #[error("memory projection backup contains invalid data: {reason}")]
    InvalidData { reason: &'static str },
}

#[cfg(test)]
mod tests {
    use lettuce_types::Revision;

    use super::*;

    #[test]
    fn projections_of_every_stored_dimension_are_backed_up() {
        let space_id = MemorySpaceId::new();
        let memory = crate::MemoryBackup {
            version: crate::MEMORY_BACKUP_VERSION,
            spaces: Vec::new(),
            retrieval_accesses: Vec::new(),
            manual_edits: Vec::new(),
            error_dismissals: Vec::new(),
            synced_cursors: Vec::new(),
            pools: Vec::new(),
            unbound_pools: vec![lettuce_memory::MemorySpaceSnapshot {
                id: space_id,
                revision: Revision::INITIAL,
                items: Vec::new(),
            }],
        };
        let projection = |dimensions: u16| BackupMemoryProjection {
            space_id,
            memory_id: MemoryId::new(),
            source_revision: "model".into(),
            dimensions,
            source_text: "Mia likes tea.".into(),
            state: BackupMemoryProjectionState::Ready {
                vector_le_hex: "0000803e".repeat(usize::from(dimensions)),
            },
            updated_at: TimestampMillis::new(1),
        };
        let mut backup = MemoryProjectionBackup {
            version: MEMORY_PROJECTION_BACKUP_VERSION,
            projections: lettuce_memory::MEMORY_EMBEDDING_DIMENSIONS
                .map(projection)
                .to_vec(),
        };
        assert_eq!(backup.canonicalize_and_validate(&memory), Ok(()));
        backup.projections = vec![projection(300)];
        assert_eq!(
            backup.canonicalize_and_validate(&memory),
            Err(MemoryProjectionBackupError::InvalidData {
                reason: "projection has unsupported dimensions",
            })
        );
    }
}
