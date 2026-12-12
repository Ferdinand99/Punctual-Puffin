-- Import from solidtime: an imported entry that a person deletes is never
-- imported again. Deleting it (by any code path, also when its user is
-- deleted) leaves its solidtime id here; the import skips those ids.
-- Only the id is kept: nothing about the entry or the person.

CREATE TABLE import_tombstones (
    org_id INTEGER NOT NULL,
    source TEXT NOT NULL,
    external_id TEXT NOT NULL,
    deleted_at TEXT NOT NULL,
    PRIMARY KEY (org_id, source, external_id)
);

CREATE TRIGGER entries_import_tombstone BEFORE DELETE ON time_entries
WHEN OLD.source = 'import' AND OLD.external_source IS NOT NULL AND OLD.external_id IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO import_tombstones (org_id, source, external_id, deleted_at)
    VALUES (OLD.org_id, OLD.external_source, OLD.external_id,
            strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));
END;
