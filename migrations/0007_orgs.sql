-- Several organisations: each person belongs to one (members.org_id), and a
-- member can be an administrator of that organisation without being an
-- instance administrator. Schema only: nobody is flagged and nothing moves,
-- so an instance with one organisation works as before.

ALTER TABLE members ADD COLUMN org_admin INTEGER NOT NULL DEFAULT 0 CHECK (org_admin IN (0, 1));

CREATE INDEX members_org ON members(org_id);
