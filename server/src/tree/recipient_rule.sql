BEGIN IMMEDIATE;
-- NULL is an explicit address. 'owner' marks a send-time copy for a resource owner.
ALTER TABLE event_recipients ADD COLUMN rule TEXT;
PRAGMA user_version=13;
COMMIT;
