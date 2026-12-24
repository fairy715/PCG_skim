-- The picture under an account's signature — a company logo (fork addition,
-- see pcg/寫信格式設計.md, stage 4). A table of its own, so that reading an
-- account, which happens all the time, never carries the image along.
-- No row is a signature without one: mail is then written and sent exactly
-- as before this table existed.
CREATE TABLE signature_images (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  -- 'image/png' | 'image/jpeg' | 'image/gif', told from the bytes.
  mime_type  TEXT NOT NULL,
  data       BLOB NOT NULL
);
