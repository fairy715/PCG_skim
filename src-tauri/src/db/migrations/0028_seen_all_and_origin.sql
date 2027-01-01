-- When every message of the folder was last compared with the server's. A star
-- put on elsewhere changes nothing that the folder's counters would show.
ALTER TABLE folders ADD COLUMN seen_all_at INTEGER;

-- The saved copy of a draft goes the same way as what it answers: its row id
-- is free for the next message to arrive.
DROP TRIGGER drafts_lose_a_deleted_original;
CREATE TRIGGER drafts_lose_a_deleted_original AFTER DELETE ON messages BEGIN
  UPDATE drafts SET reply_to_message_id = NULL WHERE reply_to_message_id = OLD.id;
  UPDATE drafts SET origin_message_id = NULL WHERE origin_message_id = OLD.id;
END;
