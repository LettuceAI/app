-- Message visibility alone decides whether a log row counts; rows that were retired
-- while their message stayed visible (cancelled turns) are removed first.
DELETE FROM companion_message_effects
 WHERE status = 'tombstoned'
   AND EXISTS (
       SELECT 1 FROM conversation_messages m
        WHERE m.conversation_id = companion_message_effects.conversation_id
          AND m.id = companion_message_effects.message_id
          AND m.visibility <> 'tombstoned');
ALTER TABLE companion_message_effects DROP COLUMN status;
