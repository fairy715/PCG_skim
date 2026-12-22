-- Images in the body of a message being written (fork addition).
-- The body as HTML, kept beside `body_text` only while the draft holds
-- something plain text cannot say — an image, for now. NULL is a plain draft,
-- stored and sent exactly as before this column existed.
ALTER TABLE drafts ADD COLUMN body_html TEXT;
-- NULL is an ordinary attached file. A value marks an image shown inside the
-- body, which refers to it as `cid:<content_id>`.
ALTER TABLE draft_attachments ADD COLUMN content_id TEXT;
