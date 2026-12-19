CREATE TABLE memory_summary_unit_embeddings (
    unit_id TEXT NOT NULL REFERENCES memory_summary_units(id) ON DELETE CASCADE,
    source_revision TEXT NOT NULL CHECK (
        length(trim(source_revision)) > 0
        AND length(CAST(source_revision AS BLOB)) <= 128
    ),
    dimensions INTEGER NOT NULL CHECK (dimensions IN (64, 128, 256, 384, 512, 768, 1024)),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    vector BLOB NOT NULL CHECK (length(vector) = dimensions * 4),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (unit_id, source_revision, dimensions, chunk_index)
) STRICT;
