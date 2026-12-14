-- First brick of the direct-chat emotion-engine consolidation (docs_local/
-- step5-companion-direct-chat-table-consolidation-plan.md): one flat, message-
-- keyed log row per companion state transition, meant to eventually replace the
-- eight per-conversation effect/state tables. This migration only CREATES the
-- table so it exists; nothing reads or writes it yet.
--
-- One row per (message, actor): the user's message seeds an actor='user' row,
-- the companion's reply an actor='companion' row. pre_state/calculated_state are
-- serialized CompanionRuntimeState (same shape the draft's pre_state_json/
-- post_state_json already carry); draft is the classifier output (relationship
-- deltas + felt/expressed/blocked emotion deltas + signal add/remove + active
-- drivers). The current emotion state of a branch is simply its tail message's
-- calculated_state, so no separate vector/session table is needed. status lets a
-- delete/revert soft-tombstone a row out of any recompute instead of deleting it.
-- conversation_id is carried for the message foreign key and per-conversation
-- reads; the branch is never stored, it is resolved through the message.
--
-- The surrogate id gives a stable ascending order for recompute; the user's
-- intended key (character, persona, message) rides as a UNIQUE constraint,
-- because SQLite cannot combine AUTOINCREMENT with a composite primary key.
CREATE TABLE companion_message_effects (
    id INTEGER PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    character_id TEXT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    persona_key TEXT NOT NULL,
    persona_id TEXT,
    message_id TEXT NOT NULL,
    actor TEXT NOT NULL CHECK (actor IN ('user', 'companion')),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'tombstoned')),
    pre_state_json TEXT NOT NULL,
    draft_json TEXT NOT NULL,
    calculated_state_json TEXT NOT NULL,
    settle_status TEXT NOT NULL DEFAULT 'processing' CHECK (settle_status IN ('processing', 'ready', 'failed')),
    summary TEXT CHECK (summary IS NULL OR length(CAST(summary AS BLOB)) <= 8192),
    enqueued_at INTEGER,
    memory_changes_json TEXT,
    source_messages_json TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (character_id, persona_key, message_id),
    FOREIGN KEY (conversation_id, message_id)
        REFERENCES conversation_messages(conversation_id, id) ON DELETE CASCADE,
    CHECK (
        (persona_id IS NULL AND persona_key = '__default__') OR
        (persona_id IS NOT NULL AND persona_key = persona_id)
    ),
    CHECK (
        (settle_status = 'processing' AND enqueued_at IS NULL) OR
        (settle_status = 'ready' AND enqueued_at IS NOT NULL) OR
        settle_status = 'failed'
    ),
    CHECK (created_at <= updated_at)
) STRICT;

CREATE INDEX companion_message_effects_conversation_idx
    ON companion_message_effects(conversation_id, id);

CREATE INDEX companion_message_effects_relationship_idx
    ON companion_message_effects(character_id, persona_key, id);
