-- Read receipts (fork addition).
-- "Ask for a read receipt", ticked on a draft and kept until it is sent.
CREATE TABLE draft_receipts (
  draft_id INTEGER PRIMARY KEY REFERENCES drafts(id) ON DELETE CASCADE
);
-- A receipt that came back: `reader` opened the mail we sent as `message_id`.
CREATE TABLE read_receipts (
  id         INTEGER PRIMARY KEY,
  account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  message_id TEXT NOT NULL,
  reader     TEXT NOT NULL,
  read_at    INTEGER NOT NULL,
  UNIQUE (account_id, message_id, reader)
);
-- Mail that asks us for a receipt, and what the user decided:
-- 0 not answered yet, 1 sent, 2 declined.
CREATE TABLE receipt_requests (
  message_pk INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
  reply_to   TEXT NOT NULL,
  state      INTEGER NOT NULL DEFAULT 0
);
