-- A group chat owns each member's relationship to the user's personas in its checkpoints.
ALTER TABLE group_companion_checkpoints
    ADD COLUMN persona_relationships_json TEXT NOT NULL DEFAULT '[]' CHECK (
        json_valid(persona_relationships_json) AND json_type(persona_relationships_json) = 'array'
    );
