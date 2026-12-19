-- The log takes rows of group chats: whose relationship a row moves, what wrote it and
-- in which order. Rows of 1:1 chats keep their values and take the defaults.
-- Nothing references this table, so it is refilled under its own name without a rename.
CREATE TEMP TABLE companion_message_effects_kept AS
SELECT id, conversation_id, message_id, character_id, persona_key, persona_id, actor,
       pre_state_json, draft_json, calculated_state_json, created_at, updated_at
  FROM main.companion_message_effects;

DROP TABLE main.companion_message_effects;

CREATE TABLE companion_message_effects (
    id INTEGER PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    -- Whose state the row holds.
    character_id TEXT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    persona_key TEXT NOT NULL,
    persona_id TEXT,
    -- 'companion' wrote the message itself, 'member' is another member of the group.
    actor TEXT NOT NULL CHECK (actor IN ('user', 'companion', 'member')),
    -- The member the relationship in this row is about; NULL means the persona.
    counterpart_character_id TEXT,
    source TEXT NOT NULL DEFAULT 'turn'
        CHECK (source IN ('turn', 'social', 'audience', 'carry')),
    ordinal INTEGER NOT NULL DEFAULT 0 CHECK (ordinal >= 0),
    -- The memory run that wrote the row.
    run_id TEXT,
    event_json TEXT CHECK (event_json IS NULL OR json_valid(event_json)),
    pre_state_json TEXT NOT NULL,
    draft_json TEXT NOT NULL,
    calculated_state_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (message_id, character_id, persona_key, source, ordinal),
    FOREIGN KEY (conversation_id, message_id)
        REFERENCES conversation_messages(conversation_id, id) ON DELETE CASCADE,
    CHECK (
        (persona_id IS NULL AND persona_key = '__default__') OR
        (persona_id IS NOT NULL AND persona_key = persona_id)
    ),
    CHECK (source <> 'turn' OR ordinal = 0),
    CHECK (counterpart_character_id IS NULL OR counterpart_character_id <> character_id),
    CHECK (created_at <= updated_at)
) STRICT;

-- A row without its message or character cannot be read and must not stop the start.
INSERT INTO companion_message_effects (
    id, conversation_id, message_id, character_id, persona_key, persona_id, actor,
    pre_state_json, draft_json, calculated_state_json, created_at, updated_at
)
SELECT id, conversation_id, message_id, character_id, persona_key, persona_id, actor,
       pre_state_json, draft_json, calculated_state_json, created_at, updated_at
  FROM temp.companion_message_effects_kept kept
 WHERE EXISTS (SELECT 1 FROM characters WHERE characters.id = kept.character_id)
   AND EXISTS (SELECT 1 FROM conversation_messages message
                WHERE message.conversation_id = kept.conversation_id AND message.id = kept.message_id)
 ORDER BY id;

DROP TABLE temp.companion_message_effects_kept;

CREATE INDEX companion_message_effects_conversation_idx
    ON companion_message_effects(conversation_id, id);

CREATE INDEX companion_message_effects_relationship_idx
    ON companion_message_effects(character_id, persona_key, id);

CREATE INDEX companion_message_effects_run_idx
    ON companion_message_effects(run_id) WHERE run_id IS NOT NULL;

-- A 1:1 chat keeps one row per persona of a message. In a group the persona is only noted
-- on the row: a second row under another persona would count the message twice.
CREATE TRIGGER companion_message_effects_group_once_insert
BEFORE INSERT ON companion_message_effects
WHEN EXISTS (
    SELECT 1 FROM companion_message_effects other
      JOIN conversations chat ON chat.id = other.conversation_id AND chat.kind = 'group'
     WHERE other.message_id = NEW.message_id AND other.character_id = NEW.character_id
       AND other.source = NEW.source AND other.ordinal = NEW.ordinal
       AND other.persona_key <> NEW.persona_key
)
BEGIN
    SELECT RAISE(ABORT, 'a group message already has this log row under another persona');
END;

CREATE TRIGGER companion_message_effects_group_once_update
BEFORE UPDATE OF message_id, character_id, persona_key, source, ordinal
ON companion_message_effects
WHEN EXISTS (
    SELECT 1 FROM companion_message_effects other
      JOIN conversations chat ON chat.id = other.conversation_id AND chat.kind = 'group'
     WHERE other.message_id = NEW.message_id AND other.character_id = NEW.character_id
       AND other.source = NEW.source AND other.ordinal = NEW.ordinal
       AND other.persona_key <> NEW.persona_key AND other.id <> OLD.id
)
BEGIN
    SELECT RAISE(ABORT, 'a group message already has this log row under another persona');
END;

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
