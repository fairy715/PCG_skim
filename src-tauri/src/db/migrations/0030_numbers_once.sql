-- Fork: a number that was a message's or a conversation's is not given out
-- again. A window, a notification or a button may still mean the old one.
CREATE TABLE last_numbers (
  kind   TEXT PRIMARY KEY,
  number INTEGER NOT NULL
) WITHOUT ROWID;
INSERT INTO last_numbers VALUES
  ('message', (SELECT coalesce(max(id), 0) FROM messages)),
  ('thread', (SELECT coalesce(max(id), 0) FROM threads));
CREATE TRIGGER messages_number_once AFTER DELETE ON messages
  WHEN OLD.id > (SELECT number FROM last_numbers WHERE kind = 'message')
BEGIN
  UPDATE last_numbers SET number = OLD.id WHERE kind = 'message';
END;
CREATE TRIGGER threads_number_once AFTER DELETE ON threads
  WHEN OLD.id > (SELECT number FROM last_numbers WHERE kind = 'thread')
BEGIN
  UPDATE last_numbers SET number = OLD.id WHERE kind = 'thread';
END;
