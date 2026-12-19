-- Every chat owns its companion state: the relationship shared per character and persona and
-- the group markers for effects applied to it have no reader left.
DROP TABLE IF EXISTS companion_relationship_states;
DROP TABLE IF EXISTS group_companion_persona_applications;

-- Sync no longer exchanges the shared relationship, so its conflicts could never be settled.
DROP TRIGGER IF EXISTS sync_conflicts_no_delete;
DELETE FROM sync_conflicts WHERE entity_kind = 'companion_relationship';
CREATE TRIGGER sync_conflicts_no_delete
BEFORE DELETE ON sync_conflicts
BEGIN
    SELECT RAISE(ABORT, 'sync conflicts are durable');
END;
DELETE FROM sync_carried_conflicts WHERE entity_kind = 'companion_relationship';
DELETE FROM purge_notices
 WHERE entity_kind = 'sync_entity' AND reason = 'conflict_carried'
   AND entity_id LIKE 'companion_relationship/%';
