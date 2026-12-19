-- The message log holds the companion state; the session row only registers the chat
-- (companion, persona, start hash, private relationship). Its emotion remnants and
-- its revision counter go, and so does the log's relationship-revision guard.
CREATE TABLE companion_session_states_registration (
    conversation_id TEXT PRIMARY KEY REFERENCES conversations(id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters(id) ON DELETE RESTRICT,
    persona_key TEXT NOT NULL,
    persona_id TEXT,
    initial_hash BLOB NOT NULL CHECK (length(initial_hash) = 32),
    private_relationship INTEGER NOT NULL DEFAULT 0 CHECK (private_relationship IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (character_id, persona_key)
        REFERENCES companion_relationship_states(character_id, persona_key) ON DELETE RESTRICT,
    CHECK (
        (persona_id IS NULL AND persona_key = '__default__') OR
        (persona_id IS NOT NULL AND persona_key = persona_id)
    ),
    CHECK (created_at <= updated_at)
) STRICT;

INSERT INTO companion_session_states_registration (
    conversation_id, character_id, persona_key, persona_id, initial_hash,
    private_relationship, created_at, updated_at
)
SELECT conversation_id, character_id, persona_key, persona_id, initial_hash,
       private_relationship, created_at, updated_at
  FROM companion_session_states;

DROP TABLE companion_session_states;

ALTER TABLE companion_session_states_registration RENAME TO companion_session_states;

CREATE TRIGGER companion_private_relationship_immutable
BEFORE UPDATE OF private_relationship ON companion_session_states
WHEN NEW.private_relationship <> OLD.private_relationship AND OLD.private_relationship = 1
BEGIN SELECT RAISE(ABORT, 'private companion relationship ownership is immutable'); END;

ALTER TABLE companion_message_effects DROP COLUMN applied_relationship_revision;
