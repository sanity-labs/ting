-- Only operations that have actually failed need an alarm. A completed
-- operation, cancellation or replacement removes its alarm with the checkpoint.
CREATE TABLE IF NOT EXISTS inference_retries(
 run TEXT PRIMARY KEY REFERENCES continuations(run) ON DELETE CASCADE,
 retries INTEGER NOT NULL, retry_at INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS provider_wakeup ON inference_retries(retry_at);
