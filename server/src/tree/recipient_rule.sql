BEGIN IMMEDIATE;
-- NULL is an explicit address. 'owner:PATH' marks a send-time copy for the owner of PATH.
ALTER TABLE event_recipients ADD COLUMN rule TEXT;
PRAGMA user_version=13;
COMMIT;
