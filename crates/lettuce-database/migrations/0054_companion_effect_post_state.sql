-- Record the runtime state as it stood right after a turn's deltas were
-- applied, alongside the pre-turn checkpoint from migration 0051. The single
-- per-conversation companion session state follows whichever branch was last
-- written, so selecting or forking a branch left the companion "feeling" like
-- the branch it came from, not the one now active. With this column a branch
-- select or fork can restore the companion state to the post-turn state of the
-- newly active branch's tail message. NULL for drafts that predate this column
-- or carry no state change; such a message is simply not a restore target and
-- the state stays where it is.
ALTER TABLE companion_turn_effect_drafts ADD COLUMN post_state_json TEXT;
