//! Persistent, incremental per-library index. All traversal, parsing and writes
//! happen on a blocking worker, with readers on the previous WAL snapshot.
use super::{Failure, Local, tags};
use crate::{auth::digest, db::now, music_ref};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::atomic::Ordering,
};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

pub(super) fn fold(v: &str) -> String {
    v.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect()
}
fn id(source: &str, kind: &str, key: &str) -> String {
    format!("{source}:{kind}_{}", &digest(key)[..32])
}

#[derive(Default)]
pub(super) struct Walk {
    pub audio: BTreeMap<String, File>,
    pub lists: BTreeMap<String, String>,
    pub skipped: usize,
}
pub(super) struct File {
    pub stamp: String,
    pub cover: String,
}
struct Known {
    id: String,
    stamp: String,
    cover: String,
}

pub(super) fn stamp(meta: &fs::Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    )
}

pub(super) fn walk(root: &Path) -> Result<Walk, Failure> {
    let mut result = Walk::default();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        // Never follow a changed ancestor through a symbolic link.
        if dir.canonicalize()? != dir {
            return Err("Library location changed".into());
        }
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                result.skipped += 1;
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path())
            } else if kind.is_file() {
                files.insert(name, entry.path());
            }
        }
        let rel = |path: &Path| {
            path.strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        let cover = [
            "cover.jpg",
            "cover.jpeg",
            "cover.png",
            "folder.jpg",
            "folder.png",
            "front.jpg",
            "front.png",
        ]
        .iter()
        .find_map(|file| {
            files
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(file))
                .map(|(_, p)| rel(p))
        })
        .unwrap_or_default();
        for path in files.values() {
            let ext = tags::extension(path);
            let audio = tags::audio(&ext);
            if !audio && !matches!(ext.as_str(), "m3u" | "m3u8") {
                continue;
            }
            let stat = fs::symlink_metadata(path)?;
            if !stat.is_file() {
                continue;
            }
            if audio {
                result.audio.insert(
                    rel(path),
                    File {
                        stamp: stamp(&stat),
                        cover: cover.clone(),
                    },
                );
            } else if stat.len() <= 2 * 1024 * 1024 {
                result.lists.insert(rel(path), stamp(&stat));
            } else {
                result.skipped += 1
            }
        }
    }
    Ok(result)
}

fn item(
    c: &Connection,
    kind: &str,
    id: &str,
    label: &str,
    search: &str,
    body: &Value,
) -> Result<(), Failure> {
    c.prepare_cached("INSERT INTO items(id,kind,sort_key,search_text,body) VALUES(?,?,?,?,?)
         ON CONFLICT(id) DO UPDATE SET sort_key=excluded.sort_key,search_text=excluded.search_text,body=excluded.body
         WHERE items.body<>excluded.body OR items.search_text<>excluded.search_text")?
     .execute(params![id,kind,fold(label),fold(search),body.to_string()])?;
    Ok(())
}

fn album_id(c: &Connection, source: &str, t: &tags::Tags) -> Result<String, Failure> {
    let base = id(
        source,
        "a",
        &format!("{}\0{}", fold(&t.album_artist), fold(&t.album)),
    );
    let mbid = uuid::Uuid::parse_str(&t.release_id)
        .ok()
        .map(|u| u.to_string())
        .unwrap_or_default();
    let existing: Option<String> = c
        .prepare_cached("SELECT id FROM editions WHERE base=? AND mbid=?")?
        .query_row(params![base, mbid], |r| r.get(0))
        .optional()?;
    if let Some(existing) = existing {
        return Ok(existing);
    }
    let first: Option<String> = c
        .prepare_cached("SELECT mbid FROM editions WHERE id=?")?
        .query_row([&base], |r| r.get(0))
        .optional()?;
    if first.is_some() && mbid.is_empty() {
        return Ok(base);
    }
    if first.as_deref() == Some("") {
        c.execute("UPDATE editions SET mbid=? WHERE id=?", params![mbid, base])?;
        return Ok(base);
    }
    let album = if first.is_none() {
        base.clone()
    } else {
        id(source, "a", &format!("{base}\0{mbid}"))
    };
    c.prepare_cached("INSERT INTO editions VALUES(?,?,?)")?
        .execute(params![base, mbid, album])?;
    Ok(album)
}

fn write_track(
    c: &Connection,
    source: &str,
    track: &str,
    path: &str,
    file: &File,
    mut t: tags::Tags,
) -> Result<(), Failure> {
    let patch: Option<(String, bool)> = c
        .prepare_cached("SELECT patch,artwork IS NOT NULL FROM track_edits WHERE id=?")?
        .query_row([track], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let mut custom = false;
    if let Some((raw, image)) = patch {
        let p: Value = serde_json::from_str(&raw)?;
        custom = image;
        if let Some(title) = p["title"].as_str() {
            t.title = title.into()
        }
        if let Some(artist) = p["artist"].as_str()
            && artist != t.artist
        {
            t.artist = artist.into();
            t.artists = vec![t.artist.clone()];
            t.album_artist = t.artist.clone();
        }
        if let Some(album) = p["album"].as_str() {
            t.album = album.into()
        }
        if let Some(year) = p["year"].as_u64() {
            t.year = year as u32
        }
        if let Some(genre) = p["genre"].as_str() {
            t.genre = genre.into()
        }
        if let Some(explicit) = p["explicit"].as_bool() {
            t.explicit = explicit
        }
    }
    let artist_id = |name: &str| id(source, "r", &fold(name));
    let album = album_id(c, source, &t)?;
    c.prepare_cached("INSERT INTO files(path,id,stamp,cover,embedded,album,album_title,album_artist,album_artist_name,year,disc,number)
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?)")?.execute(params![
        path,track,file.stamp,file.cover,t.embedded_cover||custom,album,t.album,artist_id(&t.album_artist),t.album_artist,t.year,t.disc,t.track
    ])?;
    let mut artists = vec![];
    for name in &t.artists {
        let artist = artist_id(name);
        let inserted = c
            .prepare_cached("INSERT OR IGNORE INTO credits VALUES(?,?,?)")?
            .execute(params![track, artist, name])?;
        if inserted > 0 {
            artists.push(json!({"id":artist,"name":name}));
        }
    }
    let cover = if !file.cover.is_empty() || t.embedded_cover || custom {
        super::artwork_url(track)
    } else {
        String::new()
    };
    let mut public = json!({"id":track,"provider":source,"title":t.title,"artist":t.artist,"artistId":artists[0]["id"],
        "album":t.album,"albumId":album,"artists":artists,"disc":t.disc,"track":t.track,"duration":t.duration,
        "codec":t.codec,"sampleRate":t.sample_rate,"bitrate":t.bitrate,"coverUrl":cover,"year":t.year});
    if let Some(gain) = t.replay_gain {
        public["replayGainDb"] = json!(gain)
    }
    if let Some(peak) = t.peak {
        public["replayPeak"] = json!(peak)
    }
    if t.explicit {
        public["explicit"] = json!(true)
    }
    if !t.genre.is_empty() {
        public["genre"] = json!(t.genre);
    }
    if let Some(code) = music_ref::valid_isrc(&t.isrc) {
        public["isrc"] = json!(code);
    }
    if let Some(code) = music_ref::valid_mbid(&t.artist_mbid) {
        public["artistMbid"] = json!(code);
        public["artists"][0]["artistMbid"] = json!(code);
    }
    for (field, credit) in [
        ("composer", t.composer),
        ("lyricist", t.lyricist),
        ("producer", t.producer),
        ("mood", t.mood),
    ] {
        if !credit.is_empty() {
            public[field] = json!(credit);
        }
    }
    if let Some(bpm) = t.bpm {
        public["bpm"] = json!(bpm);
    }
    if !t.recording_id.is_empty() {
        public["recordingId"] = json!(t.recording_id);
    }
    if !t.release_id.is_empty() {
        public["releaseId"] = json!(t.release_id);
    }
    item(
        c,
        "tracks",
        track,
        &t.title,
        &format!(
            "{} {} {} {} {}",
            t.title,
            t.artist,
            t.album,
            t.artists.join(" "),
            t.genre
        ),
        &public,
    )?;
    c.prepare_cached("INSERT INTO track_keys(id,title,artist,recording,isrc,added_at) VALUES(?1,?2,?3,?4,?5,?6)
        ON CONFLICT(id) DO UPDATE SET title=excluded.title,artist=excluded.artist,recording=excluded.recording,isrc=excluded.isrc")?
        .execute(params![track,music_ref::fold(&t.title),music_ref::fold(&t.artist),music_ref::valid_mbid(&t.recording_id), public["isrc"].as_str(),now()])?;
    let mood = public["mood"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(match t.bpm {
            Some(0..=89) => "Calma",
            Some(90..=119) => "Ritmo medio",
            Some(_) => "Energía",
            None => "",
        });
    let restricted = !super::Access {
        clean_only: true,
        ..Default::default()
    }
    .permitted_track(&public);
    c.prepare_cached(
        "INSERT OR REPLACE INTO track_facets(id,artist,genre,decade,mood,restricted,added)
           SELECT id,artist,?2,?3,?4,?5,added_at FROM track_keys WHERE id=?1",
    )?
    .execute(params![
        track,
        t.genre.trim().chars().take(100).collect::<String>(),
        if (1000..=2999).contains(&t.year) {
            t.year / 10 * 10
        } else {
            0
        },
        mood.trim().chars().take(100).collect::<String>(),
        restricted
    ])?;
    Ok(())
}

fn summaries(c: &Connection, source: &str) -> Result<(), Failure> {
    // SQL aggregation avoids retaining every track and album in the worker.
    c.execute_batch(
        "DELETE FROM items WHERE kind='albums' AND id NOT IN(SELECT album FROM files);
        DELETE FROM items WHERE kind='artists' AND id NOT IN(
        SELECT artist FROM credits UNION SELECT album_artist FROM files);",
    )?;
    let mut stmt = c.prepare(
        "SELECT artist,min(name) FROM (
       SELECT artist,name FROM credits UNION ALL SELECT album_artist,album_artist_name FROM files)
       GROUP BY artist",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let name: String = r.get(1)?;
        item(
            c,
            "artists",
            &id,
            &name,
            &name,
            &json!({"id":id,"provider":source,"name":name,"imageUrl":""}),
        )?;
    }
    let mut stmt=c.prepare("SELECT album,min(album_title),min(album_artist),min(album_artist_name),
        max(year),count(*),COALESCE(min(CASE WHEN id IN (SELECT id FROM track_edits WHERE artwork IS NOT NULL) THEN id END),min(CASE WHEN cover<>'' OR embedded THEN id END)) FROM files GROUP BY album")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let album: String = r.get(0)?;
        let title: String = r.get(1)?;
        let artist_id: String = r.get(2)?;
        let artist: String = r.get(3)?;
        let year: u32 = r.get(4)?;
        let count: u32 = r.get(5)?;
        let cover = r
            .get::<_, Option<String>>(6)?
            .map(|t| super::artwork_url(&t))
            .unwrap_or_default();
        item(
            c,
            "albums",
            &album,
            &title,
            &format!("{title} {artist}"),
            &json!({"id":album,"provider":source,"title":title,
            "artistId":artist_id,"artist":artist,"year":year,"trackCount":count,"coverUrl":cover}),
        )?;
    }
    Ok(())
}

pub(super) fn playlists(
    c: &Connection,
    source: &str,
    root: &Path,
    lists: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    c.execute_batch("DELETE FROM list_entries; DELETE FROM items WHERE kind='playlists'")?;
    for relative in lists.keys() {
        let path = super::safe_file(root, relative)?;
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let list = id(source, "p", relative);
        let raw = fs::read(&path)?;
        let mut count = 0;
        let mut cover = String::new();
        for line in String::from_utf8_lossy(&raw)
            .trim_start_matches('\u{feff}')
            .lines()
            .map(str::trim)
        {
            if line.is_empty() || line.starts_with('#') || line.contains("://") {
                continue;
            }
            let Some(target) = path.parent().and_then(|d| d.join(line).canonicalize().ok()) else {
                continue;
            };
            let Ok(rel) = target.strip_prefix(root) else {
                continue;
            };
            let Some((track, art)) = c
                .prepare_cached("SELECT id,cover<>'' OR embedded FROM files WHERE path=?")?
                .query_row([rel.to_string_lossy().as_ref()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
                })
                .optional()?
            else {
                continue;
            };
            if cover.is_empty() && art {
                cover = super::artwork_url(&track);
            }
            c.prepare_cached("INSERT INTO list_entries VALUES(?,?,?)")?
                .execute(params![list, count, track])?;
            count += 1;
        }
        item(
            c,
            "playlists",
            &list,
            &name,
            &name,
            &json!({"id":list,"provider":source,"title":name,
            "trackCount":count,"coverUrl":cover}),
        )?;
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct Review(pub Value);
impl std::fmt::Display for Review {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Large library change requires confirmation")
    }
}
impl std::error::Error for Review {}

/// Count retained identities rather than missing paths. A move of the
/// collection must not trigger the same warning as a disconnected disk.
fn needs_review(old: usize, removed: usize) -> bool {
    removed >= 1000 || (removed >= 10 && removed.saturating_mul(4) >= old)
}

pub(super) fn run(
    local: &Local,
    allow_empty: bool,
    confirmed: Option<&str>,
) -> Result<Value, Failure> {
    let mut db = Connection::open(&local.index)?;
    db.execute_batch("PRAGMA foreign_keys=ON;PRAGMA busy_timeout=5000;PRAGMA synchronous=NORMAL;")?;
    let root = local.root();
    let mut seen = walk(&root)?;
    local.total.store(seen.audio.len(), Ordering::Relaxed);
    let known: HashMap<String, Known> = db
        .prepare("SELECT path,id,stamp,cover FROM files")?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                Known {
                    id: r.get(1)?,
                    stamp: r.get(2)?,
                    cover: r.get(3)?,
                },
            ))
        })?
        .collect::<Result<_, _>>()?;
    if seen.audio.is_empty() && !known.is_empty() && !allow_empty {
        return Err("Empty root. Check the mount or confirm an empty scan.".into());
    }
    let lists_state = serde_json::to_string(&seen.lists)?;
    let previous: Option<String> = db
        .query_row("SELECT value FROM state WHERE name='lists'", [], |r| {
            r.get(0)
        })
        .optional()?;
    let upgrade = db
        .query_row(
            "SELECT 1 FROM state WHERE name='profile' AND value='4'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_none();
    let mut dirty = upgrade || previous.as_ref() != Some(&lists_state);
    // Most scans have no changed music. Verify paths and stamps once,
    // skipping move detection, ID allocation and aggregate scans in that case.
    if !dirty
        && seen.audio.len() == known.len()
        && seen.audio.iter().all(|(path, f)| {
            known
                .get(path)
                .is_some_and(|k| k.stamp == f.stamp && k.cover == f.cover)
        })
    {
        let snapshot: Option<String> = db
            .query_row("SELECT value FROM state WHERE name='scan'", [], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(raw) = snapshot
            && let Ok(mut status) = serde_json::from_str::<Value>(&raw)
            && status.is_object()
        {
            local.done.store(seen.audio.len(), Ordering::Relaxed);
            status["probed"] = json!(0);
            for key in ["added", "removed", "moved"] {
                status[key] = json!(0);
            }
            status["skipped"] = json!(seen.skipped);
            status["generatedAt"] = json!(now());
            db.execute(
                "UPDATE state SET value=? WHERE name='scan'",
                [status.to_string()],
            )?;
            return Ok(status);
        }
    }
    let mut by_stamp = HashMap::<&str, Vec<&Known>>::new();
    let mut used = HashSet::new();
    for (path, k) in &known {
        used.insert(k.id.clone());
        if !seen.audio.contains_key(path) {
            by_stamp.entry(&k.stamp).or_default().push(k);
        }
    }
    let mut incoming = HashMap::<&str, usize>::new();
    for (path, f) in &seen.audio {
        if !known.contains_key(path) {
            *incoming.entry(&f.stamp).or_default() += 1;
        }
    }
    let tx = db.transaction()?;
    for (path, k) in &known {
        if upgrade
            || seen
                .audio
                .get(path)
                .is_none_or(|f| f.stamp != k.stamp || f.cover != k.cover)
        {
            tx.prepare_cached("DELETE FROM files WHERE id=?")?
                .execute([&k.id])?;
            dirty = true;
        }
    }
    // The original scan date of a pre-upgrade item is unknown. Don't
    // announce the entire pre-existing library as new music.
    if upgrade && !known.is_empty() {
        tx.execute(
            "INSERT OR IGNORE INTO track_keys(id,title,artist,added_at)
           SELECT id,'','',0 FROM items WHERE kind='tracks'",
            [],
        )?;
    }
    let mut probed = 0;
    let mut retained = 0usize;
    let mut moved = 0usize;
    for (relative, file) in &seen.audio {
        local.done.fetch_add(1, Ordering::Relaxed);
        if !upgrade
            && known
                .get(relative)
                .is_some_and(|k| k.stamp == file.stamp && k.cover == file.cover)
        {
            retained += 1;
            continue;
        }
        let old = known.get(relative).or_else(|| {
            let [old] = by_stamp.get(file.stamp.as_str())?.as_slice() else {
                return None;
            };
            (incoming.get(file.stamp.as_str()) == Some(&1)).then_some(*old)
        });
        let path = super::safe_file(&root, relative)?;
        probed += 1;
        let Some(meta) = tags::read(&path) else {
            seen.skipped += 1;
            continue;
        };
        if stamp(&fs::symlink_metadata(&path)?) != file.stamp {
            return Err("File changed during scan".into());
        }
        let mut track = old
            .map(|k| k.id.clone())
            .unwrap_or_else(|| id(&local.id, "t", relative));
        if old.is_some() {
            retained += 1;
            if !known.contains_key(relative) {
                moved += 1;
            }
        }
        if old.is_none() && !used.insert(track.clone()) {
            // A moved file still owns the original public ID.
            track = id(&local.id, "t", &format!("{relative}\0{}", file.stamp));
            used.insert(track.clone());
        }
        write_track(
            &tx,
            &local.id,
            &track,
            relative,
            file,
            meta.display(Path::new(relative)),
        )?;
        dirty = true;
    }
    let removed = known.len().saturating_sub(retained);
    let total = seen.audio.len();
    if needs_review(known.len(), removed) && total > 0 {
        // The confirmation is valid only for this exact before/after pair.
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(local.id.as_bytes());
        let mut previous: Vec<_> = known.values().collect();
        previous.sort_unstable_by_key(|v| &v.id);
        for track in previous {
            digest.update(track.id.as_bytes());
            digest.update(track.stamp.as_bytes());
        }
        let mut rows = tx.prepare("SELECT id,stamp,path FROM files ORDER BY id")?;
        let mut result = rows.query([])?;
        let mut after = 0usize;
        while let Some(row) = result.next()? {
            for col in 0..3 {
                digest.update(row.get_ref(col)?.as_bytes()?);
                digest.update([0]);
            }
            after += 1;
        }
        let fingerprint = format!("{:x}", digest.finalize());
        if after > 0 && confirmed != Some(&fingerprint) {
            return Err(Box::new(Review(
                json!({"previous":known.len(),"proposed":after,"removed":removed,
                "added":after.saturating_sub(retained),"moved":moved,"confirmation":fingerprint}),
            )));
        }
    }
    if dirty {
        tx.execute(
            "DELETE FROM items WHERE kind='tracks' AND id NOT IN(SELECT id FROM files)",
            [],
        )?;
        summaries(&tx, &local.id)?;
        playlists(&tx, &local.id, &root, &seen.lists)?;
        tx.execute(
            "INSERT OR REPLACE INTO state VALUES ('lists',?)",
            [lists_state],
        )?;
    }
    let mut status = json!({"tracks":0,"albums":0,"artists":0,"playlists":0,"skipped":seen.skipped,
        "removed":removed,"moved":moved,
        "generatedAt":now(),"probed":probed});
    for (kind, count) in tx
        .prepare("SELECT kind,count(*) FROM items GROUP BY kind")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?
    {
        status[kind] = json!(count);
    }
    if status["tracks"] == 0 && !known.is_empty() && !allow_empty {
        return Err("No readable audio. Previous index retained.".into());
    }
    status["added"] = json!(
        status["tracks"]
            .as_u64()
            .unwrap_or_default()
            .saturating_sub(retained as u64)
    );
    tx.execute(
        "INSERT OR REPLACE INTO state VALUES ('scan',?)",
        [status.to_string()],
    )?;
    tx.execute("INSERT OR REPLACE INTO state VALUES ('profile','4')", [])?;
    tx.commit()?;
    Ok(status)
}
