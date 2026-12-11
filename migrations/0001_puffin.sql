-- The organisation: one row, id 1. Its time zone is used for display, day
-- limits and weeks; every stored time is UTC.
CREATE TABLE organisations (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    timezone TEXT NOT NULL DEFAULT 'Europe/Oslo',
    admin_sees_all INTEGER NOT NULL DEFAULT 1,
    max_timer_hours INTEGER NOT NULL DEFAULT 12 CHECK (max_timer_hours BETWEEN 1 AND 24),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

INSERT INTO organisations (id, name) VALUES (1, 'Punctual Puffin');
