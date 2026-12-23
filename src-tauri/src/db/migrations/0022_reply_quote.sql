-- The original of a reply or forward, quoted with its formatting (fork
-- addition). Kept apart from what the user types: these columns are written
-- only by the backend, when the draft is created, and never by a save of the
-- body.
-- The original's HTML, cleaned the way mail is cleaned for reading, its
-- images written as `cid:<content id of an image staged on this draft>`.
-- NULL is a draft without one — every new message, and every reply whose
-- original is quoted as `> ` text inside the body, as before this existed.
ALTER TABLE drafts ADD COLUMN quote_html TEXT;
-- The same original as `> ` lines under its "On … wrote:" line: what the
-- plain-text version of the message ends with.
ALTER TABLE drafts ADD COLUMN quote_text TEXT;
-- The "On … wrote:" line on its own, shown above the quoted original.
ALTER TABLE drafts ADD COLUMN quote_head TEXT;
-- 0 once the user chose to send this reply without the original.
ALTER TABLE drafts ADD COLUMN quote_on INTEGER NOT NULL DEFAULT 1;
