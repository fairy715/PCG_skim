-- A queued op the engine must not start before this unix time (fork
-- addition): a send is held a few seconds so it can still be undone.
-- 0 for every op that is due at once, which is all of them before this.
ALTER TABLE pending_ops ADD COLUMN not_before INTEGER NOT NULL DEFAULT 0;
