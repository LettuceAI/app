-- The log keeps only the state before a message, the message's delta and the state
-- after it. What the memory system does with a message is read from its own runs.
CREATE TABLE companion_message_effects_log (
    id INTEGER PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    character_id TEXT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    persona_key TEXT NOT NULL,
    persona_id TEXT,
    message_id TEXT NOT NULL,
    actor TEXT NOT NULL CHECK (actor IN ('user', 'companion')),
    pre_state_json TEXT NOT NULL,
    draft_json TEXT NOT NULL,
    calculated_state_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (character_id, persona_key, message_id),
    FOREIGN KEY (conversation_id, message_id)
        REFERENCES conversation_messages(conversation_id, id) ON DELETE CASCADE,
    CHECK (
        (persona_id IS NULL AND persona_key = '__default__') OR
        (persona_id IS NOT NULL AND persona_key = persona_id)
    ),
    CHECK (created_at <= updated_at)
) STRICT;

INSERT INTO companion_message_effects_log (
    id, conversation_id, character_id, persona_key, persona_id, message_id, actor,
    pre_state_json, draft_json, calculated_state_json, created_at, updated_at
)
SELECT id, conversation_id, character_id, persona_key, persona_id, message_id, actor,
       pre_state_json, draft_json, calculated_state_json, created_at, updated_at
  FROM companion_message_effects;

DROP TABLE companion_message_effects;

ALTER TABLE companion_message_effects_log RENAME TO companion_message_effects;

CREATE INDEX companion_message_effects_conversation_idx
    ON companion_message_effects(conversation_id, id);

CREATE INDEX companion_message_effects_relationship_idx
    ON companion_message_effects(character_id, persona_key, id);

CREATE TRIGGER sync_mark_companion_message_effects_insert
AFTER INSERT ON companion_message_effects
BEGIN
    INSERT INTO sync_conversation_marks (conversation_id, changed, scanned)
    VALUES (NEW.conversation_id, 1, 0)
    ON CONFLICT(conversation_id) DO UPDATE SET changed = changed + 1;
END;

CREATE TRIGGER sync_mark_companion_message_effects_update
AFTER UPDATE ON companion_message_effects
BEGIN
    INSERT INTO sync_conversation_marks (conversation_id, changed, scanned)
    VALUES (NEW.conversation_id, 1, 0)
    ON CONFLICT(conversation_id) DO UPDATE SET changed = changed + 1;
END;

CREATE TRIGGER sync_mark_companion_message_effects_delete
AFTER DELETE ON companion_message_effects
BEGIN
    INSERT INTO sync_conversation_marks (conversation_id, changed, scanned)
    VALUES (OLD.conversation_id, 1, 0)
    ON CONFLICT(conversation_id) DO UPDATE SET changed = changed + 1;
END;
