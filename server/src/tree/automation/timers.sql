-- The definition sequence identifies one approval interval. A schedule
-- advances only in the same transaction as its occurrence and run receipt.
CREATE TABLE IF NOT EXISTS schedules(
 definition INTEGER NOT NULL REFERENCES definitions(seq),
 handler TEXT NOT NULL, description TEXT NOT NULL, cron TEXT NOT NULL, tz TEXT NOT NULL,
 missed TEXT NOT NULL, because TEXT NOT NULL, next_ms INTEGER, previous_ms INTEGER,
 last_run TEXT REFERENCES runs(id), pending_count INTEGER NOT NULL DEFAULT 0, pending_first INTEGER,
 PRIMARY KEY(definition,handler)
) STRICT;
CREATE INDEX IF NOT EXISTS by_due_time ON schedules(next_ms) WHERE next_ms IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS retire_schedule AFTER UPDATE OF end_seq,enabled ON definitions
 WHEN NEW.end_seq IS NOT NULL OR NOT NEW.enabled
 BEGIN UPDATE schedules SET next_ms=NULL WHERE definition=NEW.seq; END;
CREATE TABLE IF NOT EXISTS occurrences(
 source INTEGER PRIMARY KEY REFERENCES events(seq), definition INTEGER NOT NULL, handler TEXT NOT NULL,
 scheduled_ms INTEGER NOT NULL, previous_ms INTEGER, first_ms INTEGER NOT NULL, missed_count INTEGER NOT NULL,
 UNIQUE(definition,handler,scheduled_ms),
 FOREIGN KEY(definition,handler) REFERENCES schedules(definition,handler)
) STRICT;
CREATE TABLE IF NOT EXISTS sent_once(
 sender TEXT NOT NULL, key TEXT NOT NULL, message TEXT NOT NULL,
 PRIMARY KEY(sender,key)
) STRICT;
