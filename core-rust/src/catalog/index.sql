PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA busy_timeout=5000;
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS state (name TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS files (
    path TEXT PRIMARY KEY, id TEXT UNIQUE NOT NULL, stamp TEXT NOT NULL,
    cover TEXT NOT NULL, embedded INTEGER NOT NULL,
    album TEXT NOT NULL, album_title TEXT NOT NULL, album_artist TEXT NOT NULL,
    album_artist_name TEXT NOT NULL, year INTEGER NOT NULL,
    disc INTEGER NOT NULL, number INTEGER NOT NULL
);
-- Used only for a user-requested disk migration. Never cache file contents.
CREATE TABLE IF NOT EXISTS relocation_files (
    id TEXT PRIMARY KEY REFERENCES files(id) ON DELETE RESTRICT,
    sha256 TEXT NOT NULL CHECK(length(sha256)=64)
);
CREATE INDEX IF NOT EXISTS files_album ON files(album,disc,number,id);
CREATE INDEX IF NOT EXISTS files_album_artist ON files(album_artist,album);
CREATE TABLE IF NOT EXISTS credits (
    track TEXT NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    artist TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY(track,artist)
);
CREATE INDEX IF NOT EXISTS credits_artist ON credits(artist,track);
-- The first edition keeps the v1 album ID. Later identified editions of
-- the same album get distinct, stable IDs even across temporary absences.
CREATE TABLE IF NOT EXISTS editions (
    base TEXT NOT NULL, mbid TEXT NOT NULL, id TEXT UNIQUE NOT NULL, PRIMARY KEY(base,mbid)
);
CREATE TABLE IF NOT EXISTS items (
    id TEXT NOT NULL UNIQUE, kind TEXT NOT NULL, sort_key TEXT NOT NULL,
    search_text TEXT NOT NULL, body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS listing ON items(kind,sort_key,id);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(
    search_text, content='items', content_rowid='rowid', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS add_search AFTER INSERT ON items BEGIN
    INSERT INTO search(rowid,search_text) VALUES(new.rowid,new.search_text);
END;
CREATE TRIGGER IF NOT EXISTS remove_search AFTER DELETE ON items BEGIN
    INSERT INTO search(search,rowid,search_text) VALUES('delete',old.rowid,old.search_text);
END;
CREATE TRIGGER IF NOT EXISTS change_search AFTER UPDATE OF search_text ON items
WHEN old.search_text<>new.search_text BEGIN
    INSERT INTO search(search,rowid,search_text) VALUES('delete',old.rowid,old.search_text);
    INSERT INTO search(rowid,search_text) VALUES(new.rowid,new.search_text);
END;
CREATE TABLE IF NOT EXISTS list_entries(
    list_id TEXT NOT NULL, position INTEGER NOT NULL, track TEXT NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    PRIMARY KEY(list_id,position)
);
CREATE INDEX IF NOT EXISTS entries_track ON list_entries(track);

-- Display-only corrections. File tags and audio are never modified.
CREATE TABLE IF NOT EXISTS track_edits(
    id TEXT PRIMARY KEY, rev TEXT NOT NULL, patch TEXT NOT NULL,
    artwork BLOB, image_type TEXT
);

-- Match musical references across servers without using a filesystem path
-- or trusting an ID from another catalog. Keep first ingestion across edits.
CREATE TABLE IF NOT EXISTS track_keys(
 id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
 title TEXT NOT NULL, artist TEXT NOT NULL, recording TEXT, isrc TEXT, added_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS keys_title ON track_keys(title,artist);
CREATE INDEX IF NOT EXISTS keys_recording ON track_keys(recording) WHERE recording IS NOT NULL;
CREATE INDEX IF NOT EXISTS keys_isrc ON track_keys(isrc) WHERE isrc IS NOT NULL;
CREATE INDEX IF NOT EXISTS keys_recent ON track_keys(added_at DESC);


-- Facets contain only identifiers and normalized attributes, not all the
-- metadata JSON. Radios and discovery never walk the filesystem.
CREATE TABLE IF NOT EXISTS track_facets(
 id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
 artist TEXT NOT NULL, genre TEXT NOT NULL COLLATE NOCASE,
 decade INTEGER NOT NULL, mood TEXT NOT NULL COLLATE NOCASE,
 restricted INTEGER NOT NULL, added INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS facet_genre ON track_facets(genre,restricted);
CREATE INDEX IF NOT EXISTS facet_decade ON track_facets(decade,restricted);
CREATE INDEX IF NOT EXISTS facet_mood ON track_facets(mood,restricted);
CREATE INDEX IF NOT EXISTS facet_artist ON track_facets(artist,added DESC);
CREATE INDEX IF NOT EXISTS facet_fresh ON track_facets(added DESC);

