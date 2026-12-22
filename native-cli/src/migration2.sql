CREATE TABLE library_identity(id BLOB PRIMARY KEY CHECK(length(id)=32));
INSERT INTO library_identity VALUES(randomblob(32));
CREATE TABLE embedding(
 id INTEGER PRIMARY KEY, version INTEGER NOT NULL, model TEXT NOT NULL,
 vector BLOB NOT NULL CHECK(length(vector)=4096),
 FOREIGN KEY(id,version) REFERENCES revision ON DELETE CASCADE
);
CREATE TABLE feedback(
 id INTEGER NOT NULL, version INTEGER NOT NULL, actor INTEGER NOT NULL REFERENCES actor,
 rating TEXT NOT NULL CHECK(rating IN ('helpful','misleading','outdated')),
 PRIMARY KEY(id,version,actor),
 FOREIGN KEY(id,version) REFERENCES revision ON DELETE CASCADE
);
CREATE TRIGGER invalidate_vector AFTER INSERT ON revision BEGIN
 DELETE FROM embedding WHERE id=NEW.id;
END;
CREATE TRIGGER invalidate_archive AFTER UPDATE OF state ON item WHEN NEW.state='archived' BEGIN
 DELETE FROM embedding WHERE id=NEW.id;
END;
CREATE TRIGGER invalidate_relations AFTER DELETE ON embedding BEGIN
 DELETE FROM edge WHERE (a=OLD.id OR b=OLD.id) AND origin='semantic';
END;
PRAGMA user_version=2;
