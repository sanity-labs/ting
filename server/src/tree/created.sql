BEGIN IMMEDIATE;
-- The first committed change follows the resource ID across moves and
-- restores, even after the original content expires. The root predates
-- commit tracking, so use its stored timestamp if it has no history.
ALTER TABLE resources ADD COLUMN created INTEGER NOT NULL DEFAULT 0;
UPDATE resources SET created = coalesce((
    SELECT created FROM commits WHERE seq = (
        SELECT min(commit_seq) FROM changes WHERE resource = resources.id
    )
), updated);
ALTER TABLE deleted ADD COLUMN created INTEGER NOT NULL DEFAULT 0;
UPDATE deleted SET created = coalesce((
    SELECT created FROM commits WHERE seq = (
        SELECT min(commit_seq) FROM changes WHERE resource = deleted.id
    )
), deleted);
PRAGMA user_version=16;
COMMIT;
