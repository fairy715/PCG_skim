-- "Remind me if there's no reply" (fork addition).
-- Asked for on a draft, kept until the draft is sent.
CREATE TABLE draft_reminders (
  draft_id INTEGER PRIMARY KEY REFERENCES drafts(id) ON DELETE CASCADE,
  days     INTEGER NOT NULL
);
-- A sent message waiting for an answer. Answered once any message in the
-- account carries `message_id` in its In-Reply-To/References.
CREATE TABLE follow_ups (
  id         INTEGER PRIMARY KEY,
  account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  message_id TEXT NOT NULL,
  subject    TEXT NOT NULL,
  recipients TEXT NOT NULL,
  sent_at    INTEGER NOT NULL,
  due_at     INTEGER NOT NULL
);
CREATE INDEX follow_ups_due ON follow_ups(due_at);
