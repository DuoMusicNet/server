pub(super) mod relocate;
use super::{Failure, Page, scan};
use crate::error::{ApiError, Result};
use rusqlite::{Connection, OptionalExtension, Params, params, params_from_iter};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::sync::Semaphore;

pub struct Local {
    pub id: String,
    pub configured: PathBuf,
    root: std::sync::RwLock<PathBuf>,
    pub index: PathBuf,
    reader: Arc<tokio::sync::Mutex<Connection>>,
    scanning: AtomicBool,
    pending_imports: AtomicUsize,
    generation: AtomicU64,
    changed: tokio::sync::watch::Sender<()>,
    pub total: AtomicUsize,
    pub done: AtomicUsize,
    status: Mutex<Value>,
    slots: Arc<Semaphore>,
}

#[derive(Clone)]
pub struct AudioFile {
    pub root: PathBuf,
    pub path: String,
    pub cover: String,
    pub embedded: bool,
    pub track: Value,
}
impl Local {
    // When the original disk has been unplugged, the configured folder is
    // retained as the identity of this source. Only an atomically committed
    // destination under the operator's configured library base can replace it.
    pub(super) fn verified_root(id: &str, data: &Path) -> Option<PathBuf> {
        let index = data.join(format!("catalog-{id}.sqlite"));
        let db =
            Connection::open_with_flags(index, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        db.query_row(
            "SELECT value FROM state WHERE name='relocated_root'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .map(PathBuf::from)
    }
    pub fn open(
        id: &str,
        path: &Path,
        data: &Path,
        folders: &super::folders::Folders,
        slots: Arc<Semaphore>,
        changed: tokio::sync::watch::Sender<()>,
    ) -> std::result::Result<Arc<Self>, Failure> {
        let root = path.canonicalize().or_else(|_| std::path::absolute(path))?;
        if data.starts_with(&root) {
            return Err("DATA_DIR must be outside every music root.".into());
        }
        let index = data.join(format!("catalog-{id}.sqlite"));
        let db = Connection::open(&index)?;
        db.execute_batch(include_str!("index.sql"))?;
        let location = root.to_str().ok_or("Invalid library path")?;
        let previous: Option<String> = db
            .query_row("SELECT value FROM state WHERE name='root'", [], |r| {
                r.get(0)
            })
            .optional()?;
        if previous.as_deref().is_some_and(|p| p != location) {
            return Err(format!("Library {id} points to a different root. Restore the configured path or use a new source ID.").into());
        }
        db.execute("INSERT OR IGNORE INTO state VALUES ('root',?)", [location])?;
        let destination: Option<String> = db
            .query_row(
                "SELECT value FROM state WHERE name='relocated_root'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let current = destination
            .map(PathBuf::from)
            .unwrap_or_else(|| root.clone());
        if current != root && !folders.in_scope(&current) {
            return Err(
                "The previously verified library location is outside the configured folder base."
                    .into(),
            );
        }
        let relocation: Option<String> = db
            .query_row("SELECT value FROM state WHERE name='relocation'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let relocation = relocation
            .map(|s| serde_json::from_str::<Value>(&s))
            .transpose()?;
        let last = db
            .query_row("SELECT value FROM state WHERE name='scan'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        Ok(Arc::new(Self {
            id: id.into(),
            configured: root,
            root: std::sync::RwLock::new(current),
            index,
            reader: Arc::new(tokio::sync::Mutex::new(db)),
            scanning: AtomicBool::new(false),
            pending_imports: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            changed,
            total: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            status: Mutex::new(json!({"lastScan":last,"error":null,"relocation":relocation})),
            slots,
        }))
    }
    pub fn root(&self) -> PathBuf {
        self.root.read().unwrap().clone()
    }
    pub fn relocating(&self) -> bool {
        self.status.lock().unwrap()["relocation"]["frozen"] == true
    }
    pub fn scan(self: &Arc<Self>, allow_empty: bool) -> bool {
        self.review_scan(allow_empty, None)
    }
    pub fn version(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    // Batch files arriving together. If another scan has already walked
    // this folder, schedule a follow-up instead of losing the last track.
    pub fn scan_after_upload(self: &Arc<Self>) {
        if self.pending_imports.fetch_add(1, Ordering::AcqRel) != 0 {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut observed = 1;
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(750)).await;
                let Some(library) = weak.upgrade() else {
                    return;
                };
                let n = library.pending_imports.load(Ordering::Acquire);
                if n == observed
                    && library.scan(false)
                    && library
                        .pending_imports
                        .compare_exchange(n, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    return;
                }
                observed = n;
            }
        });
    }
    pub fn review_scan(self: &Arc<Self>, allow_empty: bool, confirmation: Option<String>) -> bool {
        if self.scanning.swap(true, Ordering::AcqRel) {
            return false;
        }
        if self.relocating() {
            self.scanning.store(false, Ordering::Release);
            return false;
        }
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.status.lock().unwrap()["error"] = Value::Null;
        let local = self.clone();
        tokio::spawn(async move {
            let _slot = local.slots.acquire().await;
            let source = local.clone();
            let result = tokio::task::spawn_blocking(move || {
                scan::run(&source, allow_empty, confirmation.as_deref())
            })
            .await;
            let mut status = local.status.lock().unwrap();
            status["review"] = Value::Null;
            match result {
                Ok(Ok(scan)) => {
                    let updated = ["probed", "removed", "moved"]
                        .iter()
                        .any(|key| scan[*key].as_u64().unwrap_or_default() > 0)
                        || ["tracks", "albums", "artists", "playlists"]
                            .iter()
                            .any(|key| status["lastScan"][*key] != scan[*key]);
                    status["lastScan"] = scan;
                    status["error"] = Value::Null;
                    if updated {
                        local.generation.fetch_add(1, Ordering::AcqRel);
                        local.changed.send_replace(());
                    }
                }
                error => {
                    let empty = matches!(error,Ok(Err(ref err)) if err.to_string().starts_with("Empty root"));
                    let code = if let Ok(Err(ref err)) = error
                        && let Some(review) = err.downcast_ref::<scan::Review>()
                    {
                        status["review"] = review.0.clone();
                        "LARGE_CHANGE_CONFIRMATION_REQUIRED"
                    } else if empty {
                        "EMPTY_ROOT_CONFIRMATION_REQUIRED"
                    } else {
                        "SCAN_FAILED"
                    };
                    eprintln!(
                        "Index {}: {code}. Retaining the last complete generation.",
                        local.id
                    );
                    status["error"] = json!(code);
                }
            }
            local.scanning.store(false, Ordering::Release);
        });
        true
    }
    pub fn status(&self) -> Value {
        let mut status = self.status.lock().unwrap().clone();
        status["scanning"] = json!(
            self.scanning.load(Ordering::Acquire)
                || self.pending_imports.load(Ordering::Acquire) > 0
        );
        status["progress"] = json!({"processed":self.done.load(Ordering::Relaxed),"total":self.total.load(Ordering::Relaxed)});
        status
    }
    pub(super) async fn read<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // Wait asynchronously for this source. Bursts of catalog requests
        // should not tie up the blocking pool used by file streams and login.
        let mut c = self.reader.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let tx = c.transaction()?;
            let result = op(&tx)?;
            tx.commit()?;
            Ok(result)
        })
        .await
        .map_err(|_| ApiError::new(503, "INDEX_UNAVAILABLE"))?
    }
    pub async fn file(self: &Arc<Self>, id: &str) -> Result<AudioFile> {
        let id = id.to_owned();
        let local = self.clone();
        self.read(move |c| {
            let root = local.root();
            let (path, cover, embedded, stamp): (String, String, bool, String) = c
                .query_row(
                    "SELECT path,cover,embedded,stamp FROM files WHERE id=?",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?
                .ok_or_else(ApiError::missing)?;
            if local.relocating()
                && !super::safe_file(&root, &path)
                    .and_then(std::fs::symlink_metadata)
                    .is_ok_and(|m| scan::stamp(&m) == stamp)
            {
                return Err(ApiError::new(409, "LIBRARY_RELOCATING"));
            }
            Ok(AudioFile {
                root,
                path,
                cover,
                embedded,
                track: get(c, "tracks", &id)?,
            })
        })
        .await
    }
    pub async fn list(self: &Arc<Self>, kind: &str, page: Page) -> Result<Value> {
        let kind = kind.to_owned();
        self.read(move |c| {
            // The totals are committed in the same transaction as the rows.
            let total: i64 = c
                .prepare_cached("SELECT json_extract(value,'$.'||?) FROM state WHERE name='scan'")?
                .query_row([&kind], |r| r.get(0))
                .optional()?
                .unwrap_or(0);
            let items = fetch(
                c,
                "SELECT body FROM items WHERE kind=? ORDER BY sort_key,id LIMIT ? OFFSET ?",
                params![kind, page.limit, page.offset],
            )?;
            Ok(page.json(items, total))
        })
        .await
    }
    /// One SQLite snapshot per source. Rows already contain playlist counts.
    pub async fn records(
        self: &Arc<Self>,
        kind: &'static str,
        ids: Vec<String>,
    ) -> Result<Vec<Value>> {
        self.read(move |c| {
            fetch(
                c,
                "SELECT i.body FROM json_each(?2) j CROSS JOIN items i ON i.id=j.value WHERE i.kind=?1",
                params![
                    kind,
                    Value::Array(ids.into_iter().map(Value::String).collect()).to_string()
                ],
            )
        })
        .await
    }
    pub async fn detail(self: &Arc<Self>, kind: &str, id: &str) -> Result<Value> {
        let kind = kind.to_owned();
        let id = id.to_owned();
        self.read(move |c| {
            let mut value=get(c,&kind,&id)?;
            match kind.as_str(){
                "albums" => {
                    let sql="SELECT i.body FROM files f JOIN items i ON i.id=f.id
                        WHERE f.album=? ORDER BY f.disc,f.number,i.sort_key,f.id";
                    value["tracks"]=Value::Array(fetch(c,sql,[&id])?);
                }
                "playlists" => {
                    let sql="SELECT i.body FROM list_entries p JOIN items i ON i.id=p.track
                        WHERE p.list_id=? ORDER BY p.position";
                    value["tracks"]=Value::Array(fetch(c,sql,[&id])?);
                }
                "artists"=>{
                    let sql="SELECT body FROM items WHERE id IN (SELECT album FROM files WHERE album_artist=?1 UNION
                        SELECT f.album FROM credits a JOIN files f ON f.id=a.track WHERE a.artist=?1) ORDER BY sort_key,id";
                    let mut response=json!({"singles":[],"playlists":[],"playlistsStatus":"empty"});
                    response["artist"]=value;
                    response["albums"]=Value::Array(fetch(c,sql,[&id])?);
                    response["tracks"]=Value::Array(artist_tracks(c,&id,5000,0)?);
                    return Ok(response)
                }
                _=>{}
            }
            Ok(value)
        }).await
    }
    pub async fn artist_tracks(self: &Arc<Self>, id: &str, page: Page) -> Result<Value> {
        let id = id.to_owned();
        self.read(move |c| {
            let artist = get(c, "artists", &id)?;
            let total = c.query_row("SELECT count(*) FROM credits WHERE artist=?", [&id], |r| {
                r.get::<_, i64>(0)
            })?;
            let mut value = page.json(artist_tracks(c, &id, page.limit, page.offset)?, total);
            value["artist"] = artist;
            Ok(value)
        })
        .await
    }
    pub async fn featured(self: &Arc<Self>, following: Vec<String>) -> Result<Value> {
        self.read(move |c|{
            let mut result=json!({});
            for kind in ["albums","artists","playlists"]{
                let sql="SELECT body FROM items WHERE kind=? ORDER BY sort_key,id LIMIT 200";
                result[kind]=Value::Array(fetch(c,sql,[kind])?);
            }
            if !following.is_empty(){
                let q=vec!["?";following.len()].join(",");
                let sql=format!("SELECT body FROM items WHERE id IN
                    (SELECT album FROM files WHERE album_artist IN ({q})) ORDER BY sort_key,id LIMIT 200");
                result["followed"]=Value::Array(fetch(c,&sql,params_from_iter(following))?);
            }
            Ok(result)
        }).await
    }
    pub async fn search(self: &Arc<Self>, q: &str) -> Result<Value> {
        let query = scan::fold(q);
        self.read(move |c| {
            let terms = query.split_whitespace().collect::<Vec<_>>();
            let mut out = json!({"tracks":[],"albums":[],"artists":[],"playlists":[]});
            if terms.is_empty() {
                return Ok(out);
            }
            // FTS5 trigrams preserve the original substring search. Escape the FTS language
            // and check short tokens with instr(), which also handles one-character names.
            let indexed = terms
                .iter()
                .filter(|s| s.chars().count() >= 3)
                .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ");
            let mut sql = String::from("SELECT i.body FROM items i ");
            let mut args = vec![];
            if indexed.is_empty() {
                sql += "WHERE i.kind=? ";
            } else {
                sql += "JOIN search s ON s.rowid=i.rowid WHERE i.kind=? AND search MATCH ? ";
                args.push(indexed.as_str())
            }
            for term in &terms {
                if term.chars().count() < 3 {
                    sql += "AND instr(i.search_text,?)>0 ";
                    args.push(*term);
                }
            }
            sql += "ORDER BY i.sort_key,i.id LIMIT 200";
            for kind in ["tracks", "albums", "artists", "playlists"] {
                out[kind] = Value::Array(fetch(
                    c,
                    &sql,
                    params_from_iter(std::iter::once(kind).chain(args.iter().copied())),
                )?);
            }
            Ok(out)
        })
        .await
    }
}
fn get(c: &Connection, kind: &str, id: &str) -> Result<Value> {
    let s = c
        .prepare_cached("SELECT body FROM items WHERE kind=? AND id=?")?
        .query_row([kind, id], |r| r.get::<_, String>(0))
        .optional()?
        .ok_or_else(ApiError::missing)?;
    parse(&s)
}
fn parse(s: &str) -> Result<Value> {
    serde_json::from_str(s).map_err(|_| ApiError::new(500, "INVALID_INDEX"))
}
fn fetch(c: &Connection, sql: &str, args: impl Params) -> Result<Vec<Value>> {
    let mut stmt = c.prepare_cached(sql)?;
    let mut rows = stmt.query(args)?;
    let mut out = vec![];
    while let Some(row) = rows.next()? {
        out.push(parse(
            row.get_ref(0)?
                .as_str()
                .map_err(|_| ApiError::new(500, "INVALID_INDEX"))?,
        )?);
    }
    Ok(out)
}
fn artist_tracks(c: &Connection, id: &str, limit: i64, offset: i64) -> Result<Vec<Value>> {
    fetch(
        c,
        "SELECT i.body FROM credits a JOIN items i ON i.id=a.track WHERE a.artist=?
        ORDER BY i.sort_key,i.id LIMIT ? OFFSET ?",
        params![id, limit, offset],
    )
}
