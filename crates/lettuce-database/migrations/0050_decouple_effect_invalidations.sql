-- Let a plain message tombstone invalidate a companion turn effect, not only a
-- dynamic-memory suffix rewind. Rebuilds companion_turn_effect_invalidations to
-- drop the foreign key onto dynamic_memory_suffix_rewinds so an invalidation can
-- carry a Tombstone operation id with no rewind row. The migration runner
-- disables foreign keys only for this table rebuild and checks all relationships
-- before committing, then restores enforcement.

CREATE TABLE companion_turn_effect_invalidations_decoupled (
    operation_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    effect_id TEXT NOT NULL UNIQUE REFERENCES companion_turn_effects(id) ON DELETE RESTRICT,
    ordinal INTEGER NOT NULL CHECK (ordinal BETWEEN 0 AND 511),
    PRIMARY KEY (operation_id, ordinal)
) STRICT;

INSERT INTO companion_turn_effect_invalidations_decoupled ("operation_id", "conversation_id", "effect_id", "ordinal")
    SELECT "operation_id", "conversation_id", "effect_id", "ordinal" FROM companion_turn_effect_invalidations;

DROP TABLE companion_turn_effect_invalidations;

ALTER TABLE companion_turn_effect_invalidations_decoupled RENAME TO companion_turn_effect_invalidations;

CREATE TRIGGER companion_turn_effect_invalidations_immutable
BEFORE UPDATE ON companion_turn_effect_invalidations
BEGIN SELECT RAISE(ABORT, 'companion effect invalidation is immutable'); END;

CREATE TRIGGER companion_turn_effect_invalidations_no_delete
BEFORE DELETE ON companion_turn_effect_invalidations
WHEN NOT EXISTS (SELECT 1 FROM purge_authorizations WHERE owner_id IN (OLD.conversation_id, (SELECT space_id FROM dynamic_memory_suffix_rewinds WHERE operation_id = OLD.operation_id)))
BEGIN SELECT RAISE(ABORT, 'companion effect invalidation cannot be deleted'); END;
