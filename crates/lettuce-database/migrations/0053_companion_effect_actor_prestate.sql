-- Generalise the companion turn effect draft so an effect can be seeded from
-- either participant and can be rolled back. Renames user_message_id to the
-- neutral message_id, records which actor the effect came from, and stores the
-- runtime state as it stood before this turn's deltas were applied so a later
-- edit or swipe can restore that checkpoint and recompute forward.
ALTER TABLE companion_turn_effect_drafts RENAME COLUMN user_message_id TO message_id;
ALTER TABLE companion_turn_effect_drafts ADD COLUMN actor TEXT NOT NULL DEFAULT 'user' CHECK (actor IN ('user', 'companion'));
ALTER TABLE companion_turn_effect_drafts ADD COLUMN pre_state_json TEXT;
