-- Stored only in the music node database. Never mirror jobs to the directory.
CREATE TABLE IF NOT EXISTS music_rules(
 source TEXT PRIMARY KEY, binding TEXT NOT NULL, revision INTEGER NOT NULL,
 mode TEXT NOT NULL CHECK(mode IN('off','manual','automatic')), permissions TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS music_requests(
 id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 grant_id TEXT REFERENCES local_grants(id) ON DELETE CASCADE,
 source TEXT NOT NULL, binding TEXT NOT NULL, kind TEXT NOT NULL CHECK(kind IN('track','album')),
 song_key TEXT NOT NULL, song TEXT NOT NULL, note TEXT NOT NULL, consent INTEGER NOT NULL,
 status TEXT NOT NULL CHECK(status IN('pending','approved','processing','ready','rejected','cancelled','failed')),
 reply TEXT NOT NULL DEFAULT '', resource TEXT, issue TEXT,
 created INTEGER NOT NULL, updated INTEGER NOT NULL, revision INTEGER NOT NULL DEFAULT 1,
 seen INTEGER NOT NULL DEFAULT 1, send INTEGER NOT NULL DEFAULT 0, acknowledged INTEGER NOT NULL DEFAULT 0,
 attempts INTEGER NOT NULL DEFAULT 0, next_try INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS music_requests_mine ON music_requests(user_id,updated DESC);
CREATE INDEX IF NOT EXISTS music_requests_jobs ON music_requests(next_try) WHERE send=1;
CREATE INDEX IF NOT EXISTS music_requests_pending ON music_requests(status,updated DESC);
CREATE INDEX IF NOT EXISTS music_requests_grant ON music_requests(grant_id) WHERE grant_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS music_requests_duplicate ON music_requests(user_id,source,kind,song_key)
 WHERE status IN('pending','approved','processing','failed');
CREATE TRIGGER IF NOT EXISTS music_requests_grant_change BEFORE UPDATE OF state,access ON local_grants
WHEN NEW.state!='active' OR OLD.access!=NEW.access BEGIN
 DELETE FROM music_requests WHERE grant_id=OLD.id AND NEW.state!='active';
 UPDATE music_requests SET send=0,status='pending',issue='PERMISSIONS_CHANGED',updated=unixepoch()*1000,
  revision=revision+1,seen=0 WHERE grant_id=OLD.id AND send=1;
END;


-- An old version keeps only order and IDs. On restore the current catalog
-- supplies every song and checks all permissions again.
CREATE TABLE IF NOT EXISTS playlist_versions(
 playlist TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
 revision INTEGER NOT NULL, name TEXT NOT NULL, tracks TEXT NOT NULL, PRIMARY KEY(playlist,revision));
CREATE TABLE IF NOT EXISTS collection_folders(
 id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 name TEXT NOT NULL COLLATE NOCASE,updated INTEGER NOT NULL, UNIQUE(user_id,name));
CREATE TABLE IF NOT EXISTS collection_items(
 user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, kind TEXT NOT NULL, resource TEXT NOT NULL,
 folder TEXT REFERENCES collection_folders(id) ON DELETE SET NULL, tags TEXT NOT NULL,
 pinned INTEGER NOT NULL, later INTEGER NOT NULL, snapshot TEXT NOT NULL, updated INTEGER NOT NULL,
 PRIMARY KEY(user_id,kind,resource));
CREATE INDEX IF NOT EXISTS collection_by_folder ON collection_items(folder);
CREATE INDEX IF NOT EXISTS collection_by_date ON collection_items(user_id,updated DESC);
CREATE TRIGGER IF NOT EXISTS collection_remove_playlist AFTER DELETE ON playlists BEGIN
 DELETE FROM collection_items WHERE user_id=OLD.user_id AND kind='playlist' AND resource=OLD.id;
END;
CREATE TABLE IF NOT EXISTS collection_preferences(
 user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE, trends_since INTEGER, preferred TEXT NOT NULL DEFAULT '');

