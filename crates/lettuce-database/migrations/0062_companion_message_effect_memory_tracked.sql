-- Every finished companion message is logged, but only chats on dynamic memory
-- feed the post-turn memory job; this marks the rows that job may pick up.
ALTER TABLE companion_message_effects ADD COLUMN memory_tracked INTEGER NOT NULL DEFAULT 1 CHECK (memory_tracked IN (0, 1));
