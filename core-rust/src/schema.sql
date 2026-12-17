-- Compatible with the Node core schema v1; additive initialization only.
PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;
      CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS users (
        id TEXT PRIMARY KEY, username TEXT NOT NULL UNIQUE, hash TEXT NOT NULL,
        role TEXT NOT NULL CHECK(role IN ('admin','user')), rev INTEGER NOT NULL DEFAULT 0);
      CREATE TABLE IF NOT EXISTS sessions (
        digest TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        expires_at INTEGER NOT NULL, created_at INTEGER NOT NULL);
      CREATE INDEX IF NOT EXISTS sessions_user ON sessions(user_id);
      CREATE INDEX IF NOT EXISTS sessions_expiry ON sessions(expires_at);
      CREATE TABLE IF NOT EXISTS favorites (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, track_id TEXT NOT NULL,
        snapshot TEXT NOT NULL, added_at INTEGER NOT NULL, position INTEGER NOT NULL,
        PRIMARY KEY(user_id, track_id));
      CREATE INDEX IF NOT EXISTS favorites_order ON favorites(user_id, position);
      CREATE TABLE IF NOT EXISTS playlists (
        id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        name TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
      CREATE INDEX IF NOT EXISTS playlists_user ON playlists(user_id);
      CREATE TABLE IF NOT EXISTS saved_playlists (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        playlist_id TEXT NOT NULL, snapshot TEXT NOT NULL, added_at INTEGER NOT NULL,
        PRIMARY KEY(user_id, playlist_id));
      CREATE INDEX IF NOT EXISTS saved_playlists_catalog ON saved_playlists(playlist_id);
      CREATE TABLE IF NOT EXISTS saved_albums (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        album_id TEXT NOT NULL, snapshot TEXT NOT NULL, added_at INTEGER NOT NULL,
        PRIMARY KEY(user_id, album_id));
      CREATE TABLE IF NOT EXISTS playlist_tracks (
        playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE, track_id TEXT NOT NULL,
        snapshot TEXT NOT NULL, added_at INTEGER NOT NULL, position INTEGER NOT NULL,
        PRIMARY KEY(playlist_id, track_id));
      CREATE INDEX IF NOT EXISTS playlist_tracks_order ON playlist_tracks(playlist_id, position);
      CREATE TABLE IF NOT EXISTS follows (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, artist_id TEXT NOT NULL,
        name TEXT NOT NULL, image_url TEXT NOT NULL, added_at INTEGER NOT NULL,
        PRIMARY KEY(user_id, artist_id));
      CREATE TABLE IF NOT EXISTS imports (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, source TEXT NOT NULL,
        device_id TEXT NOT NULL, PRIMARY KEY(user_id, source, device_id));
      CREATE TABLE IF NOT EXISTS playlist_imports (
        user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, source TEXT NOT NULL,
        local_id TEXT NOT NULL, playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
        PRIMARY KEY(user_id, source, local_id));
      INSERT OR IGNORE INTO metadata VALUES ('schema_version', '1');

-- Linked accounts are optional. Never create a reusable local password for an
-- invited profile. All direct v1 inserts keep their original column order.
CREATE TABLE IF NOT EXISTS instance_link (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    issuer TEXT NOT NULL, origin TEXT NOT NULL, secret TEXT NOT NULL,
    owner TEXT NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    state TEXT NOT NULL CHECK(state IN ('pending','active','unlinking')),
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS external_identities (
    issuer TEXT NOT NULL, subject TEXT NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    managed INTEGER NOT NULL CHECK(managed IN (0,1)),
    PRIMARY KEY(issuer,subject), UNIQUE(issuer,user_id)
);
CREATE TABLE IF NOT EXISTS local_grants (
    id TEXT PRIMARY KEY, subject TEXT NOT NULL UNIQUE,
    username TEXT NOT NULL, role TEXT NOT NULL CHECK(role IN ('owner','member')),
    access TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending','active','revoked')),
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS linked_sessions (
    digest TEXT PRIMARY KEY REFERENCES sessions(digest) ON DELETE CASCADE,
    grant_id TEXT NOT NULL REFERENCES local_grants(id) ON DELETE RESTRICT,
    lease TEXT NOT NULL UNIQUE, expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS linked_by_grant ON linked_sessions(grant_id);
CREATE TRIGGER IF NOT EXISTS revoke_membership BEFORE UPDATE OF state,access ON local_grants
WHEN NEW.state!='active' OR OLD.access!=NEW.access BEGIN
    DELETE FROM sessions WHERE digest IN (SELECT digest FROM linked_sessions WHERE grant_id=OLD.id);
END;
CREATE TRIGGER IF NOT EXISTS remove_membership BEFORE DELETE ON local_grants BEGIN
    DELETE FROM sessions WHERE digest IN (SELECT digest FROM linked_sessions WHERE grant_id=OLD.id);
END;
CREATE TABLE IF NOT EXISTS playlist_requests (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, request_id TEXT NOT NULL,
    playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE, hash TEXT NOT NULL,
    PRIMARY KEY(user_id,request_id)
);
-- Per-installation controls. The mounted configuration stays read-only.
CREATE TABLE IF NOT EXISTS source_settings (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_events (
    seq INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL,
    action TEXT NOT NULL, target TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS trim_admin_events AFTER INSERT ON admin_events BEGIN
    DELETE FROM admin_events WHERE seq <= NEW.seq-100;
END;
CREATE TRIGGER IF NOT EXISTS record_invitation AFTER INSERT ON local_grants
WHEN NEW.role='member' BEGIN
    INSERT INTO admin_events(at,actor,action,target)
        VALUES(CAST(strftime('%s','now') AS INTEGER)*1000,'DuoMusic','member_invited',NEW.username);
END;
CREATE TRIGGER IF NOT EXISTS record_access AFTER UPDATE OF state,access ON local_grants
WHEN NEW.role='member' AND (OLD.access!=NEW.access OR OLD.state!=NEW.state) BEGIN
    INSERT INTO admin_events(at,actor,action,target)
        VALUES(CAST(strftime('%s','now') AS INTEGER)*1000,'DuoMusic',
          CASE WHEN NEW.state='revoked' THEN 'member_revoked'
               WHEN OLD.state!=NEW.state THEN 'member_active' ELSE 'member_access' END,NEW.username);
END;
-- A relayed session cannot be reused on the LAN, or vice versa.
CREATE TABLE IF NOT EXISTS relay_sessions (
    digest TEXT PRIMARY KEY REFERENCES linked_sessions(digest) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS direct_sessions (
    digest TEXT PRIMARY KEY REFERENCES relay_sessions(digest) ON DELETE CASCADE,
    origin TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_settings (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1) REFERENCES instance_link(singleton) ON DELETE CASCADE,
    endpoint TEXT NOT NULL, binding_hash TEXT NOT NULL, enabled_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_preferences (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1) REFERENCES relay_settings(singleton) ON DELETE CASCADE,
    prefer_direct INTEGER NOT NULL CHECK(prefer_direct IN (0,1))
);
CREATE TABLE IF NOT EXISTS relay_checks (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1) REFERENCES relay_settings(singleton) ON DELETE CASCADE,
    network TEXT NOT NULL CHECK(network IN ('local', 'mobile', 'other')),
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS browser_players (
    digest TEXT PRIMARY KEY REFERENCES linked_sessions(digest) ON DELETE CASCADE,
    device TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS browser_queues (
    grant_id TEXT NOT NULL REFERENCES local_grants(id) ON DELETE CASCADE,
    device TEXT NOT NULL, updated INTEGER NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY (grant_id,device)
);
CREATE INDEX IF NOT EXISTS queue_age ON browser_queues(updated);
CREATE TRIGGER IF NOT EXISTS forget_queue BEFORE UPDATE OF state,access ON local_grants
WHEN NEW.state!='active' OR OLD.access!=NEW.access BEGIN
    DELETE FROM browser_queues WHERE grant_id=OLD.id;
END;

-- Music-node policy. The directory never stores playback state. Overrides
-- follow the stable local identity across alias changes and reconnects.
CREATE TABLE IF NOT EXISTS playback_overrides (
    user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    mode TEXT NOT NULL CHECK(mode IN ('single','multiple'))
);

-- The music node owns one resumable, paused queue per listener. The frequent
-- progress updates must not rewrite a (potentially large) playlist.
CREATE TABLE IF NOT EXISTS playback_resume (
    user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    grant_id TEXT REFERENCES local_grants(id) ON DELETE CASCADE,
    queue TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS playback_progress (
    user_id TEXT PRIMARY KEY REFERENCES playback_resume(user_id) ON DELETE CASCADE,
    track TEXT NOT NULL, queue_index INTEGER NOT NULL, position REAL NOT NULL,
    shuffle INTEGER NOT NULL, repeat_mode TEXT NOT NULL, updated INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS forget_playback BEFORE UPDATE OF state,access ON local_grants
WHEN NEW.state!='active' OR OLD.access!=NEW.access BEGIN
    DELETE FROM playback_resume WHERE grant_id=OLD.id;
END;

-- Private per-account listening statistics. Only real output samples count.
CREATE TABLE IF NOT EXISTS listening_settings(
    user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    enabled INTEGER NOT NULL DEFAULT 1,
    share_owner INTEGER NOT NULL DEFAULT 0,
    since INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS listening_log(
    play_id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    grant_id TEXT REFERENCES local_grants(id) ON DELETE CASCADE,
    source TEXT NOT NULL, track TEXT NOT NULL, artist TEXT NOT NULL, album TEXT NOT NULL,
    metadata TEXT NOT NULL, started INTEGER NOT NULL, updated INTEGER NOT NULL,
    played_ms INTEGER NOT NULL, position REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS listens_by_user ON listening_log(user_id,updated DESC);
CREATE INDEX IF NOT EXISTS listens_by_time ON listening_log(user_id,started DESC,play_id DESC);
CREATE INDEX IF NOT EXISTS listens_by_track ON listening_log(user_id,track,updated DESC);
CREATE INDEX IF NOT EXISTS listens_by_grant ON listening_log(grant_id) WHERE grant_id IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS forget_listens BEFORE UPDATE OF state ON local_grants
WHEN NEW.state='revoked' BEGIN
    DELETE FROM listening_log WHERE grant_id=OLD.id;
END;

-- Direct-only mode keeps the verified binding and never opens a relay tunnel.
CREATE TABLE IF NOT EXISTS direct_only (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1) REFERENCES relay_settings(singleton) ON DELETE CASCADE
);

-- Lists are shared only after explicit creation on this server. Each track
-- retains its library ID so a read always applies the viewer's grant.
CREATE TABLE IF NOT EXISTS shared_lists (
  id TEXT PRIMARY KEY, creator TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  grant_id TEXT REFERENCES local_grants(id) ON DELETE CASCADE,
  name TEXT NOT NULL, revision INTEGER NOT NULL, updated INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS shared_lists_creator ON shared_lists(creator);
CREATE TABLE IF NOT EXISTS shared_songs (
  list_id TEXT NOT NULL REFERENCES shared_lists(id) ON DELETE CASCADE,
  track TEXT NOT NULL, source TEXT NOT NULL, body TEXT NOT NULL, position INTEGER NOT NULL,
  contributor TEXT REFERENCES users(id) ON DELETE SET NULL, PRIMARY KEY(list_id,track));
CREATE INDEX IF NOT EXISTS shared_order ON shared_songs(list_id,position);
CREATE TRIGGER IF NOT EXISTS revoke_lists BEFORE UPDATE OF state ON local_grants
WHEN NEW.state='revoked' BEGIN
  DELETE FROM shared_lists WHERE grant_id=OLD.id;
END;

-- Owner-only resource incidents carry no usernames, media, paths or logs.
CREATE TABLE IF NOT EXISTS node_incidents (
    id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, target TEXT NOT NULL,
    opened INTEGER NOT NULL, resolved INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS node_incident_active ON node_incidents(kind,target) WHERE resolved IS NULL;
CREATE INDEX IF NOT EXISTS node_incident_resolved ON node_incidents(resolved);
-- Rotating snapshots are separate from all operator and installer copies.
CREATE TABLE IF NOT EXISTS maintenance(
    id INTEGER PRIMARY KEY CHECK(id=1),
    daily INTEGER NOT NULL DEFAULT 0 CHECK(daily IN (0,1)),
    attempted INTEGER NOT NULL DEFAULT 0, finished INTEGER NOT NULL DEFAULT 0,
    failure TEXT
);
INSERT OR IGNORE INTO maintenance (id) VALUES(1);
CREATE TABLE IF NOT EXISTS managed_snapshots(
    id TEXT PRIMARY KEY, created INTEGER NOT NULL,
    bytes INTEGER NOT NULL, verified INTEGER NOT NULL, manifest_sha TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS smart_playlists(
    id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL, rule TEXT NOT NULL, revision INTEGER NOT NULL, updated INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS smart_owner ON smart_playlists(user_id,updated DESC);
