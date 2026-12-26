CREATE TABLE IF NOT EXISTS resource_extract(
  resource_id INTEGER PRIMARY KEY REFERENCES resource(id) ON DELETE CASCADE,
  media_type TEXT NOT NULL,
  extractor TEXT NOT NULL,
  extracted_text TEXT NOT NULL,
  metadata_json TEXT NOT NULL,
  updated INTEGER NOT NULL DEFAULT(unixepoch())
);

CREATE TABLE IF NOT EXISTS chunk_embedding(
  id INTEGER NOT NULL,
  version INTEGER NOT NULL,
  chunk_idx INTEGER NOT NULL,
  snippet TEXT NOT NULL,
  model TEXT NOT NULL,
  vector BLOB NOT NULL CHECK(length(vector)=4096),
  PRIMARY KEY(id, chunk_idx),
  FOREIGN KEY(id, version) REFERENCES revision(id, version) ON DELETE CASCADE
);

INSERT OR IGNORE INTO chunk_embedding(id, version, chunk_idx, snippet, model, vector)
  SELECT e.id, e.version, 0, '', e.model, e.vector FROM embedding e;

CREATE TABLE IF NOT EXISTS comment(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  item_id INTEGER NOT NULL,
  version INTEGER NOT NULL,
  actor INTEGER NOT NULL REFERENCES actor(id),
  body TEXT NOT NULL,
  created INTEGER NOT NULL DEFAULT(unixepoch()),
  FOREIGN KEY(item_id, version) REFERENCES revision(id, version) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS comment_by_item ON comment(item_id, id DESC);

ALTER TABLE feedback ADD COLUMN note TEXT NOT NULL DEFAULT '';

DROP TRIGGER IF EXISTS invalidate_vector;
CREATE TRIGGER invalidate_vector AFTER INSERT ON revision BEGIN
  DELETE FROM embedding WHERE id=NEW.id;
  DELETE FROM chunk_embedding WHERE id=NEW.id;
END;

DROP TRIGGER IF EXISTS invalidate_archive;
CREATE TRIGGER invalidate_archive AFTER UPDATE OF state ON item WHEN NEW.state='archived' BEGIN
  DELETE FROM embedding WHERE id=NEW.id;
  DELETE FROM chunk_embedding WHERE id=NEW.id;
END;

CREATE TRIGGER IF NOT EXISTS invalidate_chunk_relations AFTER DELETE ON chunk_embedding
WHEN NOT EXISTS(SELECT 1 FROM chunk_embedding WHERE id=OLD.id)
BEGIN
  DELETE FROM edge WHERE (a=OLD.id OR b=OLD.id) AND origin='semantic';
END;

PRAGMA user_version=3;
