-- Follow-ups to zone reconciliation: refused stays get their own id (an
-- audit subject) and are settled on the review page; deleted hours keep ids
-- that are never used again.

-- A refused stay needs a look until the person has seen it (seen_at). Its
-- id is never reused, so the audit log never points at another row. Rows
-- from before this upgrade count as seen: earlier versions also recorded
-- stays that only the zone's own entries covered (recorded by them, so
-- nothing was refused), and those cannot be told apart here.
CREATE TABLE zone_refusals_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    zone_id INTEGER NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    zone_start_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    seen_at TEXT,
    UNIQUE (zone_id, zone_start_at)
);
INSERT INTO zone_refusals_new (zone_id, user_id, zone_start_at, created_at, seen_at)
SELECT zone_id, user_id, zone_start_at, created_at,
       strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
  FROM zone_refusals
 ORDER BY created_at, zone_id, zone_start_at;
DROP TABLE zone_refusals;
ALTER TABLE zone_refusals_new RENAME TO zone_refusals;
CREATE INDEX zone_refusals_user ON zone_refusals(user_id);

-- Deleted hours: the same table with an id that is never reused.
CREATE TABLE zone_tombstones_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    zone_id INTEGER NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    zone_start_at TEXT NOT NULL,
    from_at TEXT NOT NULL,
    zone_end_at TEXT,
    created_at TEXT NOT NULL
);
INSERT INTO zone_tombstones_new
       (id, zone_id, user_id, zone_start_at, from_at, zone_end_at, created_at)
SELECT id, zone_id, user_id, zone_start_at, from_at, zone_end_at, created_at
  FROM zone_tombstones;
DROP TABLE zone_tombstones;
ALTER TABLE zone_tombstones_new RENAME TO zone_tombstones;
CREATE INDEX zone_tombstones_zone ON zone_tombstones(zone_id);
CREATE INDEX zone_tombstones_user ON zone_tombstones(user_id);
