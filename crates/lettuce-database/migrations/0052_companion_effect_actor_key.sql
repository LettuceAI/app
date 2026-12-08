-- Finish the per-actor companion turn effect the actor column from migration
-- 0051 anticipated: let a single turn carry one effect per participant. The
-- draft table and its two delta child tables were still keyed by
-- (conversation_id, turn_id) alone, so only one draft fit per turn — the one
-- seeded from the user's message at send. This rebuilds all three so the actor
-- joins the key, letting the companion's own reply seed a second draft on the
-- same turn with its own pre-state checkpoint. The external foreign keys from
-- the effect head and its content-limit twin reference the preserved
-- (conversation_id, turn_id, effect_id) unique key, so they stay intact. The
-- migration runner disables foreign keys for this rebuild and checks every
-- relationship before committing, then restores enforcement.

CREATE TABLE companion_turn_effect_drafts_actor_keyed (
    conversation_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    effect_id TEXT NOT NULL UNIQUE,
    message_id TEXT,
    actor TEXT NOT NULL DEFAULT 'user' CHECK (actor IN ('user', 'companion')),
    pre_state_json TEXT,
    closeness_delta REAL NOT NULL CHECK (closeness_delta BETWEEN -2.0 AND 2.0),
    trust_delta REAL NOT NULL CHECK (trust_delta BETWEEN -2.0 AND 2.0),
    affection_delta REAL NOT NULL CHECK (affection_delta BETWEEN -2.0 AND 2.0),
    tension_delta REAL NOT NULL CHECK (tension_delta BETWEEN -2.0 AND 2.0),
    stability_delta REAL NOT NULL CHECK (stability_delta BETWEEN -2.0 AND 2.0),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (conversation_id, turn_id, actor),
    UNIQUE (conversation_id, turn_id, effect_id),
    FOREIGN KEY (conversation_id, turn_id)
        REFERENCES conversation_turns(conversation_id, id) ON DELETE CASCADE,
    FOREIGN KEY (conversation_id, message_id)
        REFERENCES conversation_messages(conversation_id, id) ON DELETE RESTRICT
) STRICT;

INSERT INTO companion_turn_effect_drafts_actor_keyed
    (conversation_id, turn_id, effect_id, message_id, actor, pre_state_json,
     closeness_delta, trust_delta, affection_delta, tension_delta, stability_delta, created_at)
    SELECT conversation_id, turn_id, effect_id, message_id, actor, pre_state_json,
     closeness_delta, trust_delta, affection_delta, tension_delta, stability_delta, created_at
    FROM companion_turn_effect_drafts;

DROP TABLE companion_turn_effect_drafts;

ALTER TABLE companion_turn_effect_drafts_actor_keyed RENAME TO companion_turn_effect_drafts;

CREATE TABLE companion_turn_effect_emotion_deltas_actor_keyed (
    conversation_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    actor TEXT NOT NULL DEFAULT 'user' CHECK (actor IN ('user', 'companion')),
    kind TEXT NOT NULL CHECK (kind IN ('felt', 'expressed', 'blocked')),
    warmth REAL NOT NULL CHECK (warmth BETWEEN -1.0 AND 1.0),
    trust REAL NOT NULL CHECK (trust BETWEEN -1.0 AND 1.0),
    calm REAL NOT NULL CHECK (calm BETWEEN -1.0 AND 1.0),
    vulnerability REAL NOT NULL CHECK (vulnerability BETWEEN -1.0 AND 1.0),
    longing REAL NOT NULL CHECK (longing BETWEEN -1.0 AND 1.0),
    hurt REAL NOT NULL CHECK (hurt BETWEEN -1.0 AND 1.0),
    tension REAL NOT NULL CHECK (tension BETWEEN -1.0 AND 1.0),
    irritation REAL NOT NULL CHECK (irritation BETWEEN -1.0 AND 1.0),
    affection_intensity REAL NOT NULL CHECK (affection_intensity BETWEEN -1.0 AND 1.0),
    reassurance_need REAL NOT NULL CHECK (reassurance_need BETWEEN -1.0 AND 1.0),
    PRIMARY KEY (conversation_id, turn_id, actor, kind),
    FOREIGN KEY (conversation_id, turn_id, actor)
        REFERENCES companion_turn_effect_drafts(conversation_id, turn_id, actor) ON DELETE CASCADE
) STRICT;

INSERT INTO companion_turn_effect_emotion_deltas_actor_keyed
    (conversation_id, turn_id, actor, kind, warmth, trust, calm, vulnerability,
     longing, hurt, tension, irritation, affection_intensity, reassurance_need)
    SELECT conversation_id, turn_id, 'user', kind, warmth, trust, calm, vulnerability,
     longing, hurt, tension, irritation, affection_intensity, reassurance_need
    FROM companion_turn_effect_emotion_deltas;

DROP TABLE companion_turn_effect_emotion_deltas;

ALTER TABLE companion_turn_effect_emotion_deltas_actor_keyed RENAME TO companion_turn_effect_emotion_deltas;

CREATE TABLE companion_turn_effect_signal_changes_actor_keyed (
    conversation_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    actor TEXT NOT NULL DEFAULT 'user' CHECK (actor IN ('user', 'companion')),
    change_kind TEXT NOT NULL CHECK (change_kind IN ('added', 'removed')),
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    value TEXT NOT NULL CHECK (length(trim(value)) > 0 AND length(CAST(value AS BLOB)) <= 256),
    PRIMARY KEY (conversation_id, turn_id, actor, change_kind, ordinal),
    FOREIGN KEY (conversation_id, turn_id, actor)
        REFERENCES companion_turn_effect_drafts(conversation_id, turn_id, actor) ON DELETE CASCADE
) STRICT;

INSERT INTO companion_turn_effect_signal_changes_actor_keyed
    (conversation_id, turn_id, actor, change_kind, ordinal, value)
    SELECT conversation_id, turn_id, 'user', change_kind, ordinal, value
    FROM companion_turn_effect_signal_changes;

DROP TABLE companion_turn_effect_signal_changes;

ALTER TABLE companion_turn_effect_signal_changes_actor_keyed RENAME TO companion_turn_effect_signal_changes;
