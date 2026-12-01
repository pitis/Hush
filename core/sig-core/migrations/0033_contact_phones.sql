-- A contact's phone number (E.164): their storage record's (`storage_phone`), else the phone's
-- contact sync's (`phone`). The desktop app, on macOS, matches it to the Mac's Contacts for a photo.
-- Every storage record is read once more for it.
ALTER TABLE conversations ADD COLUMN storage_phone TEXT;
ALTER TABLE conversations ADD COLUMN phone TEXT;
UPDATE storage_sync SET details_read = 0;
