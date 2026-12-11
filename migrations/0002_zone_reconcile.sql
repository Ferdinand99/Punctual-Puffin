-- Zone reconciliation: zone entries keep the stay they were made from,
-- zones know when they last started making entries, and refused stays and
-- deleted hours are remembered.

-- When the zone last started making entries (made, switched on, linked to
-- a project, or its project unarchived); nothing is made or made longer
-- from before it. Existing zones count from the upgrade: an earlier version
-- may have linked, switched or archived them after they were made, so their
-- past is not made into entries.
ALTER TABLE zones ADD COLUMN active_since TEXT NOT NULL DEFAULT '1970-01-01T00:00:00Z';
UPDATE zones SET active_since = strftime('%Y-%m-%dT%H:%M:%SZ', 'now');

-- A zone entry: the start of the stay it was made from (never edited). A
-- stay that other entries cut into has one entry per uncovered piece.
ALTER TABLE time_entries ADD COLUMN zone_start_at TEXT;
UPDATE time_entries SET zone_start_at = start_at
 WHERE source = 'zone' AND zone_id IS NOT NULL;
CREATE INDEX entries_zone_start ON time_entries(zone_id, zone_start_at)
    WHERE zone_start_at IS NOT NULL;

-- A zone entry that a timer took over (the timer was started while the zone
-- entry ran, which stopped it), or another zone's entry: the entry that took
-- over. The zone takes the stay back after that entry ends.
ALTER TABLE time_entries ADD COLUMN taken_over_by INTEGER;

-- Stays of a zone that the person's other entries covered so fully that no
-- zone entry was made (the other entries were flagged once).
CREATE TABLE zone_refusals (
    zone_id INTEGER NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    zone_start_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (zone_id, zone_start_at)
);
CREATE INDEX zone_refusals_user ON zone_refusals(user_id);

-- Hours of a zone stay whose entries the person deleted (from_at to
-- zone_end_at), one row per delete: never made into an entry again.
-- zone_end_at NULL: a running entry was deleted (at created_at), so the rest
-- of that stay is covered too.
CREATE TABLE zone_tombstones (
    id INTEGER PRIMARY KEY,
    zone_id INTEGER NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    zone_start_at TEXT NOT NULL,
    from_at TEXT NOT NULL,
    zone_end_at TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX zone_tombstones_zone ON zone_tombstones(zone_id);
CREATE INDEX zone_tombstones_user ON zone_tombstones(user_id);
