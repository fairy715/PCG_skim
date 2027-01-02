-- Fork: until now a folder that was empty when it was first looked at, or whose
-- download the server broke off, could be missing old mail for good. Walk those
-- folders once more where the server has more than is here. 0 is no message
-- number: it stands for "from the top".
UPDATE folders SET backfill_done = 0, backfill_seq_floor = 0
 WHERE backfill_done = 1
   AND account_id IN (SELECT id FROM accounts WHERE provider NOT IN ('pop3', 'local'));
