-- Widen memory_embedding_projections dimensions to include 384d (Matryoshka)
-- and 1024d (Eidos 2 Pro native).

CREATE TABLE memory_embedding_projections_v6 (
    space_id TEXT NOT NULL REFERENCES memory_spaces(id) ON DELETE CASCADE,
    memory_id TEXT NOT NULL,
    source_revision TEXT NOT NULL CHECK (
        length(trim(source_revision)) > 0
        AND length(CAST(source_revision AS BLOB)) <= 128
    ),
    dimensions INTEGER NOT NULL CHECK (dimensions IN (64, 128, 256, 384, 512, 768, 1024)),
    source_text TEXT NOT NULL CHECK (
        length(trim(source_text)) > 0
        AND length(CAST(source_text AS BLOB)) <= 134217728
    ),
    status TEXT NOT NULL CHECK (status IN ('ready', 'repair_needed')),
    vector BLOB,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (space_id, memory_id, source_revision, dimensions),
    CHECK (
        (status = 'ready' AND vector IS NOT NULL AND length(vector) = dimensions * 4)
        OR (status = 'repair_needed' AND vector IS NULL)
    )
) STRICT;

INSERT INTO memory_embedding_projections_v6 ("space_id", "memory_id", "source_revision", "dimensions", "source_text", "status", "vector", "updated_at")
    SELECT "space_id", "memory_id", "source_revision", "dimensions", "source_text", "status", "vector", "updated_at" FROM memory_embedding_projections;

DROP TABLE memory_embedding_projections;

ALTER TABLE memory_embedding_projections_v6 RENAME TO memory_embedding_projections;

CREATE INDEX memory_embedding_projections_lookup_idx
    ON memory_embedding_projections(space_id, source_revision, dimensions, status, memory_id);
