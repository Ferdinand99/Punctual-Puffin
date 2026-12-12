-- Client and tag names are unique per organisation without regard to case,
-- also outside ASCII (Ø and ø, Å and å are the same name). The columns'
-- COLLATE NOCASE only folds ASCII, so each name gets a key: the name with
-- full Unicode case folding as Rust writes it (`names::key`), with its own
-- unique index.
--
-- Rows made before this migration (no page made any: only SQL did) get the
-- ASCII-lowered name, which is exactly what NOCASE compared, so the new index
-- cannot clash with them. A row inserted without a key gets the same default
-- from the trigger; the pages always write the full key.

ALTER TABLE clients ADD COLUMN name_key TEXT NOT NULL DEFAULT '';
UPDATE clients SET name_key = lower(name);
CREATE UNIQUE INDEX clients_name_key ON clients(org_id, name_key);
CREATE TRIGGER clients_name_key_default AFTER INSERT ON clients
WHEN NEW.name_key = ''
BEGIN
    UPDATE clients SET name_key = lower(NEW.name) WHERE id = NEW.id;
END;

ALTER TABLE tags ADD COLUMN name_key TEXT NOT NULL DEFAULT '';
UPDATE tags SET name_key = lower(name);
CREATE UNIQUE INDEX tags_name_key ON tags(org_id, name_key);
CREATE TRIGGER tags_name_key_default AFTER INSERT ON tags
WHEN NEW.name_key = ''
BEGIN
    UPDATE tags SET name_key = lower(NEW.name) WHERE id = NEW.id;
END;
