-- Chat pictures were looked for without most contacts' profile keys (a contact sync from the
-- phone drops them) and without imported groups' picture paths: chats without a picture are
-- looked at again, and every storage record is read once more for the profile key it carries.
UPDATE conversations SET avatar_checked_at = 0 WHERE avatar IS NULL;
UPDATE storage_sync SET details_read = 0;
