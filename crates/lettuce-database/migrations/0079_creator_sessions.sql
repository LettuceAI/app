-- Keep prior save receipts when a session is reopened for editing.
CREATE TABLE creator_saved_versions (
    workflow_id TEXT NOT NULL REFERENCES creation_workflows(id) ON DELETE CASCADE,
    workflow_revision INTEGER NOT NULL,
    proposal_id TEXT NOT NULL UNIQUE,
    target_id TEXT NOT NULL,
    target_revision INTEGER NOT NULL,
    applied_at INTEGER NOT NULL,
    PRIMARY KEY (workflow_id, workflow_revision)
) STRICT;

DROP TRIGGER creation_apply_receipts_immutable_delete;
CREATE TRIGGER creation_apply_receipts_immutable_delete
BEFORE DELETE ON creation_apply_receipts
WHEN NOT EXISTS (SELECT 1 FROM creator_saved_versions
    WHERE workflow_id = OLD.workflow_id AND proposal_id = OLD.proposal_id AND target_id = OLD.persona_id)
BEGIN SELECT RAISE(ABORT, 'creation apply receipts are immutable'); END;

DROP TRIGGER creation_character_apply_receipts_immutable_delete;
CREATE TRIGGER creation_character_apply_receipts_immutable_delete
BEFORE DELETE ON creation_character_apply_receipts
WHEN NOT EXISTS (SELECT 1 FROM creator_saved_versions
    WHERE workflow_id = OLD.workflow_id AND proposal_id = OLD.proposal_id AND target_id = OLD.character_id)
BEGIN SELECT RAISE(ABORT, 'creation character apply receipts are immutable'); END;

-- History can only be removed while tearing down the whole workflow, after
-- detaching its current proposal. Individual edits and rounds stay immutable.
DROP TRIGGER creation_round_immutable_delete;
CREATE TRIGGER creation_round_immutable_delete
BEFORE DELETE ON creation_inference_rounds
WHEN EXISTS (SELECT 1 FROM creation_workflows WHERE id = OLD.workflow_id AND current_proposal_id IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'creation history is immutable'); END;

DROP TRIGGER creation_tool_call_immutable_delete;
CREATE TRIGGER creation_tool_call_immutable_delete
BEFORE DELETE ON creation_admitted_tool_calls
WHEN EXISTS (SELECT 1 FROM creation_workflows WHERE id = OLD.workflow_id AND current_proposal_id IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'creation history is immutable'); END;

DROP TRIGGER creation_turns_immutable_delete;
CREATE TRIGGER creation_turns_immutable_delete
BEFORE DELETE ON creation_turns
WHEN EXISTS (SELECT 1 FROM creation_workflows WHERE id = OLD.workflow_id AND current_proposal_id IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'creation history is immutable'); END;

DROP TRIGGER creation_proposals_immutable_delete;
CREATE TRIGGER creation_proposals_immutable_delete
BEFORE DELETE ON creation_proposals
WHEN EXISTS (SELECT 1 FROM creation_workflows WHERE id = OLD.workflow_id AND current_proposal_id IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'creation history is immutable'); END;
