-- A reminder that has come due is announced once with a Windows notification
-- (fork addition). 1 once it has been, so the next look doesn't say it again.
ALTER TABLE follow_ups ADD COLUMN notified INTEGER NOT NULL DEFAULT 0;
