-- Privacy: when a user account is deleted (the Users page), the database's
-- foreign keys remove or clear every row that refers to the person. The
-- import's member links hold the user id without a foreign key, so they go
-- here; user ids can be given again, and a stale link would hand a later
-- import's entries to someone else.
CREATE TRIGGER users_delete_import_links AFTER DELETE ON users
BEGIN
    DELETE FROM import_map WHERE kind = 'member' AND local_id = OLD.id;
END;
