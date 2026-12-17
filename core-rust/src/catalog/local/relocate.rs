//! Two-phase, content-verified relocation. No file names supplied by a
//! browser, no writes to the music volume, and no guessing between twins.
//! Only a requested relocation hashes media. Ordinary scans stay incremental.
use super::{Failure, Local, scan};
use crate::db::now;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

type Error = &'static str;
type Outcome<T> = Result<T, Error>;
const CHANGED: &str = "RELOCATION_CHANGED";
const UNAVAILABLE: &str = "RELOCATION_UNAVAILABLE";
const MISMATCH: &str = "RELOCATION_MISMATCH";

struct Entry {
    id: String,
    path: String,
    checksum: String,
}
pub(in crate::catalog) struct Plan {
    destination: PathBuf,
    seen: scan::Walk,
    matches: BTreeMap<String, String>, // target path -> previous public ID
    summary: Value,
    checksum: String,
}
fn read_digest(path: &Path, expected: &str, buffer: &mut [u8]) -> Result<(String, u64), Failure> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let st = file.metadata()?;
    if !st.is_file() || scan::stamp(&st) != expected {
        return Err(CHANGED.into());
    }
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    loop {
        let n = file.read(buffer)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > st.len() {
            return Err(CHANGED.into());
        }
        hash.update(&buffer[..n]);
    }
    if bytes != st.len()
        || scan::stamp(&file.metadata()?) != expected
        || scan::stamp(&fs::symlink_metadata(path)?) != expected
    {
        return Err(CHANGED.into());
    }
    Ok((format!("{:x}", hash.finalize()), bytes))
}
fn database(local: &Local) -> Result<Connection, Failure> {
    let db = Connection::open(&local.index)?;
    db.execute_batch("PRAGMA foreign_keys=ON;PRAGMA busy_timeout=5000;")?;
    Ok(db)
}
fn verify_walk(root: &Path, seen: &scan::Walk) -> Result<(), Failure> {
    let end = scan::walk(root)?;
    if end.lists != seen.lists
        || end.audio.len() != seen.audio.len()
        || seen.audio.iter().any(|(path, f)| {
            !end.audio
                .get(path)
                .is_some_and(|v| v.stamp == f.stamp && v.cover == f.cover)
        })
    {
        return Err(CHANGED.into());
    }
    Ok(())
}
fn digest_field(hash: &mut Sha256, s: &str) {
    hash.update((s.len() as u64).to_be_bytes());
    hash.update(s.as_bytes());
}
fn list_signature(db: &Connection) -> Result<String, Failure> {
    let mut hash = Sha256::new();
    let mut statement=db.prepare("SELECT i.id,coalesce(l.track,'') FROM items i LEFT JOIN list_entries l ON l.list_id=i.id WHERE i.kind='playlists' ORDER BY i.id,l.position")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        digest_field(&mut hash, row.get_ref(0)?.as_str()?);
        digest_field(&mut hash, row.get_ref(1)?.as_str()?);
    }
    Ok(format!("{:x}", hash.finalize()))
}

impl Local {
    pub(in crate::catalog) fn begin_move(
        &self,
        action: &str,
        confirmation: Option<&str>,
    ) -> Outcome<Value> {
        if self.pending_imports.load(Ordering::Acquire) > 0
            || self.scanning.swap(true, Ordering::AcqRel)
        {
            return Err("SOURCE_BUSY");
        }
        let mut status = self.status.lock().unwrap();
        let mut saved = status["relocation"].clone();
        let frozen = saved["frozen"] == true;
        let valid = match action {
            "prepare" => !frozen,
            "preview" | "cancel" => frozen,
            "apply" => {
                frozen
                    && confirmation.is_some()
                    && saved["preview"]["confirmation"].as_str() == confirmation
            }
            _ => false,
        };
        if !valid {
            self.scanning.store(false, Ordering::Release);
            return Err(CHANGED);
        }
        if !frozen {
            saved = json!({"frozen":false})
        }
        saved["error"] = Value::Null;
        saved["preview"] = Value::Null;
        // Hold off even the automatic scan at startup until commit or cancel.
        status["relocation"] = saved.clone();
        status["relocation"]["frozen"] = json!(true);
        status["relocation"]["action"] = json!(action);
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        Ok(saved)
    }
    pub(in crate::catalog) async fn move_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.slots.acquire().await.expect("library slot")
    }
    pub(in crate::catalog) fn finish_move(&self, mut prior: Value, result: Outcome<Value>) {
        let mut status = self.status.lock().unwrap();
        match result {
            Ok(info) => {
                if info["applied"] == true {
                    status["lastScan"] = info["scan"].clone();
                    status["error"] = Value::Null;
                    status["review"] = Value::Null;
                    self.generation.fetch_add(1, Ordering::AcqRel);
                    self.changed.send_replace(());
                }
                status["relocation"] = info
            }
            Err(code) => {
                prior["error"] = json!(code);
                status["relocation"] = prior
            }
        }
        self.scanning.store(false, Ordering::Release)
    }

    pub(in crate::catalog) fn prepare_move(&self, cancel: bool) -> Result<Value, Failure> {
        let root = self.root();
        let mut db = database(self)?;
        let seen = scan::walk(&root)?;
        let indexed = db
            .prepare("SELECT path,id,stamp FROM files ORDER BY path")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                ))
            })?
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        if indexed.is_empty()
            || indexed.len() != seen.audio.len()
            || indexed
                .iter()
                .any(|(p, (_, stamp))| !seen.audio.get(p).is_some_and(|f| f.stamp == *stamp))
        {
            return Err("RELOCATION_SCAN_FIRST".into());
        }
        let mut buffer = vec![0; 256 * 1024];
        let mut manifest = Vec::with_capacity(indexed.len());
        let mut bytes = 0u64;
        self.total.store(indexed.len(), Ordering::Relaxed);
        for (path, (id, stamp)) in &indexed {
            let file = super::super::safe_file(&root, path)?;
            let (sha, len) = read_digest(&file, stamp, &mut buffer)?;
            bytes = bytes.saturating_add(len);
            manifest.push((id, sha));
            self.done.fetch_add(1, Ordering::Relaxed);
        }
        verify_walk(&root, &seen)?;
        let tx = db.transaction()?;
        if cancel {
            let mut query = tx.prepare("SELECT sha256 FROM relocation_files WHERE id=?")?;
            for (id, sha) in &manifest {
                if query
                    .query_row([id], |r| r.get::<_, String>(0))
                    .optional()?
                    .as_ref()
                    != Some(sha)
                {
                    return Err(CHANGED.into());
                }
            }
            drop(query);
            tx.execute("DELETE FROM state WHERE name='relocation'", [])?;
            tx.execute("DELETE FROM relocation_files", [])?;
            tx.commit()?;
            return Ok(Value::Null);
        }
        tx.execute("DELETE FROM relocation_files", [])?;
        for (id, sha) in manifest {
            tx.prepare_cached("INSERT INTO relocation_files(id,sha256) VALUES (?,?)")?
                .execute(params![id, sha])?;
        }
        let status = json!({"frozen":true,"tracks":indexed.len(),"bytes":bytes,
            "preparedAt":now(),"operation":uuid::Uuid::new_v4().to_string()});
        tx.execute(
            "INSERT OR REPLACE INTO state VALUES ('relocation',?)",
            [status.to_string()],
        )?;
        tx.commit()?;
        Ok(status)
    }

    pub(in crate::catalog) fn plan_move(
        &self,
        destination: PathBuf,
        key: &str,
        prior: &Value,
    ) -> Result<Plan, Failure> {
        let db = database(self)?;
        let prior_files=db.prepare("SELECT f.path,f.id,h.sha256 FROM files f JOIN relocation_files h ON h.id=f.id ORDER BY f.path")?
            .query_map([],|r|Ok(Entry{path:r.get(0)?,id:r.get(1)?,checksum:r.get(2)?}))?
            .collect::<Result<Vec<_>,_>>()?;
        if prior_files.is_empty() || prior["tracks"] != prior_files.len() {
            return Err(CHANGED.into());
        }
        let mut old: BTreeMap<_, _> = prior_files
            .into_iter()
            .map(|f| (f.path.clone(), f))
            .collect();
        let seen = scan::walk(&destination)?;
        self.total.store(seen.audio.len(), Ordering::Relaxed);
        let mut digest = Sha256::new();
        for field in [
            self.id.as_str(),
            prior["operation"].as_str().ok_or(CHANGED)?,
            key,
            destination.to_str().ok_or(CHANGED)?,
        ] {
            digest_field(&mut digest, field)
        }
        let mut by_checksum: HashMap<String, Vec<String>> = HashMap::new();
        let mut matches = BTreeMap::new();
        let mut buffer = vec![0; 256 * 1024];
        for (path, file) in &seen.audio {
            let sound = super::super::safe_file(&destination, path)?;
            let (sha, _) = read_digest(&sound, &file.stamp, &mut buffer)?;
            for field in [path, &file.stamp, &file.cover, &sha] {
                digest_field(&mut digest, field)
            }
            if old.get(path).is_some_and(|entry| entry.checksum == sha) {
                matches.insert(path.clone(), old.remove(path).unwrap().id);
            } else {
                by_checksum.entry(sha).or_default().push(path.clone());
            }
            self.done.fetch_add(1, Ordering::Relaxed);
        }
        for (path, stamp) in &seen.lists {
            let file = super::super::safe_file(&destination, path)?;
            let (sha, _) = read_digest(&file, stamp, &mut buffer)?;
            for field in [path, stamp, &sha] {
                digest_field(&mut digest, field)
            }
        }
        let same = matches.len();
        let mut remaining: HashMap<String, Vec<String>> = HashMap::new();
        for entry in old.into_values() {
            remaining.entry(entry.checksum).or_default().push(entry.id)
        }
        let mut ambiguous = 0;
        for (sha, paths) in by_checksum {
            if let Some(ids) = remaining.get(&sha) {
                if paths.len() == 1 && ids.len() == 1 {
                    matches.insert(paths[0].clone(), ids[0].clone());
                } else {
                    ambiguous += paths.len().min(ids.len())
                }
            }
        }
        let missing = prior["tracks"].as_u64().unwrap() as usize - matches.len() - ambiguous;
        let extra = seen.audio.len() - matches.len() - ambiguous;
        let complete = missing == 0 && extra == 0 && ambiguous == 0 && seen.skipped == 0;
        verify_walk(&destination, &seen)?;
        let summary = json!({"folder":key,"matched":matches.len(),"missing":missing,"extra":extra,
            "ambiguous":ambiguous,"renamed":matches.len()-same,"skipped":seen.skipped,"complete":complete});
        Ok(Plan {
            destination,
            seen,
            matches,
            summary,
            checksum: format!("{:x}", digest.finalize()),
        })
    }

    pub(in crate::catalog) fn check_plan(
        &self,
        mut plan: Plan,
        mut prior: Value,
        confirmation: Option<String>,
    ) -> Result<Value, Failure> {
        let apply = confirmation.is_some();
        if let Some(ref expected) = confirmation
            && (*expected != plan.checksum || plan.summary["complete"] != true)
        {
            return Err(CHANGED.into());
        }
        if plan.summary["complete"] != true {
            prior["preview"] = plan.summary;
            return Ok(prior);
        }
        verify_walk(&plan.destination, &plan.seen)?;
        let mut db = database(self)?;
        let tx = db.transaction()?;
        let lists_before = list_signature(&tx)?;
        // NUL cannot occur in a real filesystem path. A temporary namespace
        // allows swaps and cycles without deleting rows, credits or edits.
        let count = tx.execute("UPDATE files SET path=char(0)||id", [])?;
        if count != plan.matches.len() {
            return Err(CHANGED.into());
        }
        for (path, id) in &plan.matches {
            let f = &plan.seen.audio[path];
            if tx
                .prepare_cached("UPDATE files SET path=?,stamp=?,cover=? WHERE id=?")?
                .execute(params![path, f.stamp, f.cover, id])?
                != 1
            {
                return Err(CHANGED.into());
            }
        }
        scan::playlists(&tx, &self.id, &plan.destination, &plan.seen.lists)?;
        if list_signature(&tx)? != lists_before {
            if apply {
                return Err(MISMATCH.into());
            }
            plan.summary["complete"] = json!(false);
            plan.summary["playlistsChanged"] = json!(true);
        }
        if !apply {
            tx.rollback()?;
            if plan.summary["complete"] == true {
                plan.summary["confirmation"] = json!(plan.checksum)
            }
            prior["preview"] = plan.summary;
            return Ok(prior);
        }
        // Verify the exact set again before publishing through the same WAL
        // transaction as the root. Crash recovery can see only old or new.
        verify_walk(&plan.destination, &plan.seen)?;
        let mut scan = self.status.lock().unwrap()["lastScan"].clone();
        if !scan.is_object() {
            return Err(CHANGED.into());
        }
        scan["generatedAt"] = json!(now());
        scan["moved"] = plan.summary["renamed"].clone();
        for field in ["added", "removed", "probed"] {
            scan[field] = json!(0)
        }
        tx.execute(
            "INSERT OR REPLACE INTO state VALUES ('lists',?)",
            [serde_json::to_string(&plan.seen.lists)?],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO state VALUES ('scan',?)",
            [scan.to_string()],
        )?;
        tx.execute(
            "DELETE FROM state WHERE name IN ('relocation','relocated_root')",
            [],
        )?;
        if plan.destination != self.configured {
            tx.execute(
                "INSERT INTO state VALUES ('relocated_root',?)",
                [plan.destination.to_str().ok_or(CHANGED)?],
            )?;
        }
        tx.execute("DELETE FROM relocation_files", [])?;
        let _reader = self.reader.blocking_lock();
        tx.commit()?;
        *self.root.write().unwrap() = plan.destination;
        Ok(json!({"applied":true,"matched":count,"scan":scan}))
    }
}

pub(in crate::catalog) fn code(error: Failure) -> Error {
    match error.to_string().as_str() {
        CHANGED => CHANGED,
        MISMATCH => MISMATCH,
        "RELOCATION_SCAN_FIRST" => "RELOCATION_SCAN_FIRST",
        _ => UNAVAILABLE,
    }
}
