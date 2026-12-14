-- A 1:1 companion chat owns its relationship in its message log: the session row no longer
-- points at a shared relationship, and the per-chat relationship table goes.
CREATE TABLE companion_session_states_owned (
    conversation_id TEXT PRIMARY KEY REFERENCES conversations(id) ON DELETE RESTRICT,
    character_id TEXT NOT NULL REFERENCES characters(id) ON DELETE RESTRICT,
    persona_key TEXT NOT NULL,
    persona_id TEXT,
    initial_hash BLOB NOT NULL CHECK (length(initial_hash) = 32),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (
        (persona_id IS NULL AND persona_key = '__default__') OR
        (persona_id IS NOT NULL AND persona_key = persona_id)
    ),
    CHECK (created_at <= updated_at)
) STRICT;

INSERT INTO companion_session_states_owned (
    conversation_id, character_id, persona_key, persona_id, initial_hash, created_at, updated_at
)
SELECT conversation_id, character_id, persona_key, persona_id, initial_hash, created_at, updated_at
  FROM companion_session_states;

DROP TABLE companion_conversation_relationship_states;

DROP TABLE companion_session_states;

ALTER TABLE companion_session_states_owned RENAME TO companion_session_states;
