-- Direct-chat emotion consolidation (docs_local/step5-...): the flat log
-- becomes the single source of truth, so it must carry everything the legacy
-- effect tables did. This adds the shared-relationship revision that a turn's
-- write produced (previously only on companion_turn_effect_drafts.
-- applied_relationship_revision), so the revert/rollback paths and the memory
-- job can read it from the log instead of the drafts table that is being dropped.
-- Nullable: rows that predate the column (and the greeting/seed rows) carry none.
ALTER TABLE companion_message_effects ADD COLUMN applied_relationship_revision INTEGER;
