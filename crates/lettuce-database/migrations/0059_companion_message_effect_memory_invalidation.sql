-- Direct-chat emotion consolidation (docs_local/step5-...): the memory-job stop
-- signal moves onto the single log table. A companion effect can be invalidated
-- for the memory job in two ways: (a) a source message is deleted — read from
-- message visibility, needs no column — or (b) a dynamic-memory suffix rewind
-- marks it invalid WITHOUT deleting any message and WITHOUT rewinding emotion.
-- Case (b) must not touch the emotion `status` column (that would wrongly drop the
-- row from the branch-tail emotion read), so it gets its own memory-only marker.
-- NULL = not memory-invalidated; a timestamp = invalidated at that moment. This
-- replaces the companion_turn_effect_invalidations table for the live read path.
ALTER TABLE companion_message_effects ADD COLUMN memory_invalidated_at INTEGER;
