-- A dynamic-memory suffix rewind keeps the list of companion effects it invalidated on
-- its own record, so companion_turn_effect_invalidations can be dropped. The ids are
-- carried over unchanged: the rewind's request digest was computed over them.
ALTER TABLE dynamic_memory_suffix_rewinds ADD COLUMN invalidated_effect_ids_json TEXT;

DROP TRIGGER dynamic_memory_suffix_rewinds_immutable;

UPDATE dynamic_memory_suffix_rewinds
   SET invalidated_effect_ids_json = (
       SELECT json_group_array(effect_id)
         FROM (SELECT effect_id
                 FROM companion_turn_effect_invalidations i
                WHERE i.operation_id = dynamic_memory_suffix_rewinds.operation_id
                ORDER BY i.ordinal))
 WHERE EXISTS (SELECT 1 FROM companion_turn_effect_invalidations i
                WHERE i.operation_id = dynamic_memory_suffix_rewinds.operation_id);

CREATE TRIGGER dynamic_memory_suffix_rewinds_immutable
BEFORE UPDATE ON dynamic_memory_suffix_rewinds
BEGIN SELECT RAISE(ABORT, 'dynamic-memory suffix rewind is immutable'); END;
