ALTER TABLE conversation_settings ADD COLUMN companion_pause INTEGER NOT NULL DEFAULT 0 CHECK (companion_pause IN (0, 1));
