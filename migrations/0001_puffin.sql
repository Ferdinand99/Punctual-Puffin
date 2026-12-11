-- Puffin's schema. Every stored time is UTC text `YYYY-MM-DDTHH:MM:SSZ`;
-- days without a time (absences) are local dates `YYYY-MM-DD`. The users table
-- is vole-kit's.
--
-- Every `id` is AUTOINCREMENT: the audit log points at rows by id, so an id
-- must never be given again after its row is deleted.

-- The organisation: one row, id 1. Its time zone is the kit's `timezone`
-- setting (one source: `org::timezone`), used for display, day limits and
-- weeks.
CREATE TABLE organisations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    admin_sees_all INTEGER NOT NULL DEFAULT 1,
    max_timer_hours INTEGER NOT NULL DEFAULT 12 CHECK (max_timer_hours BETWEEN 1 AND 24),
    -- The public holidays that lower the weekly target: 'no' (Norway) or 'none'.
    holiday_calendar TEXT NOT NULL DEFAULT 'no' CHECK (holiday_calendar IN ('no', 'none')),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

INSERT INTO organisations (id, name) VALUES (1, 'Punctual Puffin');

CREATE TABLE clients (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    name TEXT NOT NULL COLLATE NOCASE,
    archived INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    UNIQUE (org_id, name)
);

CREATE TABLE projects (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    client_id INTEGER REFERENCES clients(id) ON DELETE SET NULL,
    name TEXT NOT NULL,
    color TEXT NOT NULL DEFAULT 'slate',
    counts_toward_target INTEGER NOT NULL DEFAULT 1,
    archived INTEGER NOT NULL DEFAULT 0,
    -- Kept for import; not in the UI.
    billable_default INTEGER NOT NULL DEFAULT 0,
    billable_rate_cents INTEGER,
    estimated_s INTEGER,
    created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

-- Kept for import; not in the UI.
CREATE TABLE tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    done INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE tags (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    name TEXT NOT NULL COLLATE NOCASE,
    UNIQUE (org_id, name)
);

-- One row per person who tracks time (made on the first visit).
CREATE TABLE members (
    user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    workout_project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,
    joined_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

-- A person's weekly target over time: each row holds from its Monday
-- (`valid_from`, a local date) until the next row; before the first row there
-- is no target. NULL = no target from that week. The minutes are a multiple
-- of five (a full day, a fifth, is whole minutes) and at most 120 hours (a
-- full day is at most 24 hours). 37.5 h = 2250.
CREATE TABLE member_targets (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- IS, not =: date() of a malformed value is NULL, and a NULL check passes.
    valid_from TEXT NOT NULL CHECK (date(valid_from) IS valid_from AND strftime('%w', valid_from) IS '1'),
    weekly_target_min INTEGER CHECK (weekly_target_min IS NULL
        OR (weekly_target_min BETWEEN 5 AND 7200 AND weekly_target_min % 5 = 0)),
    UNIQUE (user_id, valid_from)
);

-- A person's vacation days for a calendar year; a year without a row has the
-- default (25).
CREATE TABLE member_vacation (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    year INTEGER NOT NULL CHECK (year BETWEEN 1900 AND 9999),
    days INTEGER NOT NULL CHECK (days BETWEEN 0 AND 366),
    UNIQUE (user_id, year)
);

CREATE TABLE pinned_projects (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    position INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, project_id)
);

CREATE TABLE zones (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    public_id TEXT NOT NULL UNIQUE,                       -- 'pz_' + 16 base62, named in the Home Assistant recipe
    name TEXT NOT NULL,
    project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,  -- NULL = only log the events
    enter_delay_s INTEGER NOT NULL DEFAULT 180 CHECK (enter_delay_s BETWEEN 0 AND 3600),
    leave_grace_s INTEGER NOT NULL DEFAULT 600 CHECK (leave_grace_s BETWEEN 0 AND 7200),
    max_open_h INTEGER NOT NULL DEFAULT 12 CHECK (max_open_h BETWEEN 1 AND 24),
    close_at_midnight INTEGER NOT NULL DEFAULT 1,
    active INTEGER NOT NULL DEFAULT 1,
    -- When the zone last started making entries (created, switched on, or
    -- linked to a project); no entry is made or extended from before it.
    active_since TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

CREATE TABLE zone_tags (
    zone_id INTEGER NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (zone_id, tag_id)
);

CREATE TABLE time_entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,
    task_id INTEGER REFERENCES tasks(id) ON DELETE SET NULL,
    description TEXT NOT NULL DEFAULT '',
    start_at TEXT NOT NULL,
    end_at TEXT CHECK (end_at IS NULL OR end_at > start_at),
    source TEXT NOT NULL CHECK (source IN ('manual', 'timer', 'zone', 'workout', 'import')),
    status TEXT NOT NULL DEFAULT 'ok' CHECK (status IN ('ok', 'needs_review')),
    review_reason TEXT CHECK (review_reason IN ('auto_closed', 'stopped_by_other', 'late_event',
        'edited_by_other', 'workout_changed', 'possible_duplicate')),
    -- 1 = a person has taken over; automation never changes the entry.
    locked INTEGER NOT NULL DEFAULT 0,
    zone_id INTEGER REFERENCES zones(id) ON DELETE SET NULL,
    -- A zone entry: the start of the stay it was made from (never edited).
    -- A stay that other entries cut into has one entry per uncovered piece.
    zone_start_at TEXT,
    billable INTEGER NOT NULL DEFAULT 0,
    billable_rate_cents INTEGER,
    external_source TEXT,
    external_id TEXT,
    created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,   -- NULL = the system
    updated_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    CHECK ((status = 'ok') = (review_reason IS NULL))
);
CREATE UNIQUE INDEX entries_one_running ON time_entries(user_id) WHERE end_at IS NULL;
CREATE INDEX entries_user_start ON time_entries(user_id, start_at);
CREATE INDEX entries_project ON time_entries(project_id);
CREATE INDEX entries_zone ON time_entries(zone_id);
CREATE INDEX entries_zone_start ON time_entries(zone_id, zone_start_at)
    WHERE zone_start_at IS NOT NULL;
CREATE UNIQUE INDEX entries_external ON time_entries(org_id, external_source, external_id)
    WHERE external_id IS NOT NULL;

CREATE TABLE entry_tags (
    entry_id INTEGER NOT NULL REFERENCES time_entries(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (entry_id, tag_id)
);

CREATE TABLE breaks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    entry_id INTEGER NOT NULL REFERENCES time_entries(id) ON DELETE CASCADE,
    start_at TEXT,
    end_at TEXT,
    minutes INTEGER,
    CHECK ((minutes IS NOT NULL AND minutes > 0 AND start_at IS NULL AND end_at IS NULL)
        OR (minutes IS NULL AND start_at IS NOT NULL AND (end_at IS NULL OR end_at > start_at)))
);
CREATE INDEX breaks_entry ON breaks(entry_id);
CREATE UNIQUE INDEX breaks_one_open ON breaks(entry_id) WHERE start_at IS NOT NULL AND end_at IS NULL;

CREATE TABLE absences (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    day TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('holiday', 'sickness')),
    -- The minutes of a part of a day. A full day stores none: it is a fifth
    -- of the weekly target in effect on its day, so it follows the target.
    minutes INTEGER,
    -- A full day: counts as one day of the vacation balance.
    full_day INTEGER NOT NULL DEFAULT 0 CHECK (full_day IN (0, 1)),
    note TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'ok' CHECK (status IN ('ok', 'needs_review')),
    review_reason TEXT CHECK (review_reason IN ('edited_by_other')),
    created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    updated_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    CHECK ((full_day = 1 AND minutes IS NULL)
        OR (full_day = 0 AND minutes IS NOT NULL AND minutes BETWEEN 1 AND 1440)),
    CHECK ((status = 'ok') = (review_reason IS NULL))
);
CREATE INDEX absences_user_day ON absences(user_id, day);

CREATE TABLE hook_keys (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('zone', 'workout')),
    label TEXT NOT NULL DEFAULT '',
    key_hash TEXT NOT NULL UNIQUE,
    key_prefix TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    last_used_at TEXT,
    revoked_at TEXT
);

CREATE TABLE zone_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    zone_id INTEGER NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    key_id INTEGER REFERENCES hook_keys(id) ON DELETE SET NULL,
    kind TEXT NOT NULL CHECK (kind IN ('enter', 'leave')),
    occurred_at TEXT NOT NULL,
    received_at TEXT NOT NULL,
    event_id TEXT,
    outcome TEXT NOT NULL CHECK (outcome IN ('recorded', 'duplicate', 'conflict', 'too_old', 'in_future'))
);
CREATE UNIQUE INDEX zone_events_dedupe_id ON zone_events(zone_id, event_id)
    WHERE outcome = 'recorded' AND event_id IS NOT NULL;
CREATE UNIQUE INDEX zone_events_dedupe_at ON zone_events(zone_id, kind, occurred_at)
    WHERE outcome = 'recorded';
CREATE INDEX zone_events_zone_at ON zone_events(zone_id, occurred_at);
CREATE INDEX zone_events_user ON zone_events(user_id);
CREATE INDEX zone_events_occurred ON zone_events(occurred_at);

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
-- zone_end_at): never made into an entry again. zone_end_at NULL: a running
-- entry was deleted, so the rest of that stay is covered too.
CREATE TABLE zone_tombstones (
    zone_id INTEGER NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    zone_start_at TEXT NOT NULL,
    from_at TEXT NOT NULL,
    zone_end_at TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (zone_id, zone_start_at)
);
CREATE INDEX zone_tombstones_user ON zone_tombstones(user_id);

CREATE TABLE workouts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    origin TEXT NOT NULL CHECK (origin IN ('garmin', 'health', 'other')),
    dedupe_key TEXT NOT NULL,
    external_id TEXT,
    start_at TEXT NOT NULL,
    duration_s INTEGER NOT NULL CHECK (duration_s BETWEEN 60 AND 86400),
    activity_type TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    entry_id INTEGER REFERENCES time_entries(id) ON DELETE SET NULL,
    -- The person deleted the entry: never make it again.
    dismissed INTEGER NOT NULL DEFAULT 0,
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    UNIQUE (user_id, dedupe_key)
);
CREATE INDEX workouts_entry ON workouts(entry_id);

-- Deleting an entry (by any code path) marks its workout as dismissed before
-- the link is cleared, so the same workout is never made into an entry again.
CREATE TRIGGER entries_dismiss_workout BEFORE DELETE ON time_entries
BEGIN
    UPDATE workouts SET dismissed = 1 WHERE entry_id = OLD.id;
END;

CREATE TABLE imports (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL REFERENCES organisations(id),
    kind TEXT NOT NULL CHECK (kind IN ('solidtime')),
    started_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    file_sha256 TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('done', 'failed')),
    summary_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE import_map (
    org_id INTEGER NOT NULL,
    source TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('client', 'project', 'task', 'tag', 'member')),
    external_id TEXT NOT NULL,
    local_id INTEGER NOT NULL,
    PRIMARY KEY (org_id, source, kind, external_id)
);

-- Who changed what. actor_user_id NULL = the system.
CREATE TABLE audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL,
    at TEXT NOT NULL,
    actor_user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    subject_user_id INTEGER REFERENCES users(id) ON DELETE CASCADE,
    subject_kind TEXT NOT NULL,
    subject_id INTEGER NOT NULL,
    action TEXT NOT NULL,
    before_json TEXT,
    after_json TEXT
);
CREATE INDEX audit_subject ON audit_log(subject_kind, subject_id);
CREATE INDEX audit_subject_user ON audit_log(subject_user_id);

CREATE TABLE exports (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    org_id INTEGER NOT NULL,
    subject_user_id INTEGER REFERENCES users(id) ON DELETE CASCADE,
    requested_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    kind TEXT NOT NULL CHECK (kind IN ('timesheet', 'report')),
    format TEXT NOT NULL CHECK (format IN ('docx', 'pdf', 'csv')),
    period_from TEXT NOT NULL,
    period_to TEXT NOT NULL,
    needs_review_count INTEGER NOT NULL,
    at TEXT NOT NULL
);
