BEGIN IMMEDIATE;
ALTER TABLE continuations ADD COLUMN retries INTEGER NOT NULL DEFAULT 0;
ALTER TABLE continuations ADD COLUMN retry_at INTEGER;
CREATE INDEX provider_wakeup ON continuations(retry_at) WHERE retry_at IS NOT NULL;
PRAGMA user_version=16;
COMMIT;
