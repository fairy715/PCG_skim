-- Whom a message went to unseen. Only the sender's own copy says so.
ALTER TABLE messages ADD COLUMN bcc_addrs TEXT;

-- 1 once the user has changed the draft, 2 when the app then ended with it
-- still open. NULL for drafts from before this was kept.
ALTER TABLE drafts ADD COLUMN edited INTEGER;
