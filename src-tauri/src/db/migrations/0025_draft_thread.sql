-- Where a reply belongs, written down when it is started. It was looked up
-- when the reply was sent, in the message it answers — which may be archived
-- or deleted by then, and its row id given to another message.
-- JSON: {"inReplyTo": id, "references": [ids]}, all without angle brackets.
ALTER TABLE drafts ADD COLUMN thread_refs TEXT;

UPDATE drafts SET thread_refs =
  (SELECT json_object('inReplyTo', m.message_id,
                      'references', json(COALESCE(m.references_ids, '[]')))
     FROM messages m
    WHERE m.id = drafts.reply_to_message_id AND m.message_id IS NOT NULL
      AND m.account_id = drafts.account_id)
 WHERE reply_to_message_id IS NOT NULL;

-- A draft must not go on naming a message that is gone: the row id is free
-- for the next one to arrive, and the AI co-author reads what the id names.
CREATE TRIGGER drafts_lose_a_deleted_original AFTER DELETE ON messages BEGIN
  UPDATE drafts SET reply_to_message_id = NULL WHERE reply_to_message_id = OLD.id;
END;
