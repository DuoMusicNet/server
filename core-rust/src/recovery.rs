//! Operator-only snapshots. Never create an empty live database as a side
//! effect of checking a path. Restores always target a new private directory.
use crate::{catalog, db};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MANIFEST: &str = "manifest.json";
const SETTINGS: &str = "sources.snapshot.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Manifest {
    format: u8,
    version: String,
    #[serde(default)]
    build_id: Option<String>,
    service: String,
    server_id: String,
    created_at: i64,
    files: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Entry {
    name: String,
    sha256: String,
    size: u64,
    root: Option<String>,
}

const DB_NAME: &str = "core.sqlite";
const SERVICE: &str = "music";
fn index(file: &str) -> bool {
    file.strip_prefix("catalog-")
        .and_then(|v| v.strip_suffix(".sqlite"))
        .is_some_and(catalog::valid_source)
}
fn regular(p: &Path) -> Result<u64> {
    let m = p.symlink_metadata()?;
    if !m.is_file() {
        return Err("Expected a regular file, not a symlink".into());
    }
    Ok(m.len())
}
fn create_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?)
}
fn hash(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}
fn open(path: &Path) -> Result<Connection> {
    regular(path)?;
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}
fn metadata(c: &Connection, key: &str) -> Result<String> {
    Ok(
        c.query_row("SELECT value FROM metadata WHERE key=?", [key], |r| {
            r.get(0)
        })?,
    )
}
fn validate_identity(c: &Connection) -> Result<String> {
    if metadata(c, "schema_version")? != "1" || metadata(c, "service")? != SERVICE {
        return Err("Snapshot belongs to another service or schema".into());
    }
    let id = metadata(c, "server_id")?;
    uuid::Uuid::parse_str(&id)?;
    Ok(id)
}
fn verify_sqlite(c: &Connection) -> Result<()> {
    let result: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    let foreign: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
        [],
        |r| r.get(0),
    )?;
    if result != "ok" || foreign {
        return Err("SQLite consistency check failed".into());
    }
    Ok(())
}
fn clear_nonportable(c: &Connection) -> Result<()> {
    {
        // Restoring an old node cannot replay an already dispatched order.
        if c.table_exists(None, "music_requests")? {
            c.execute("UPDATE music_requests SET send=0,status='pending',issue='PERMISSIONS_CHANGED',revision=revision+1,seen=0 WHERE send=1",[])?;
        }
        if c.table_exists(None, "local_grants")? {
            c.execute("UPDATE local_grants SET state='revoked' WHERE state='pending' AND substr(subject,1,5)='link:'",[])?;
        }
        if c.table_exists(None, "managed_snapshots")? {
            c.execute("DELETE FROM managed_snapshots", [])?;
        }
        if c.table_exists(None, "maintenance")? {
            c.execute("DELETE FROM maintenance", [])?;
        }
    }
    Ok(())
}

fn copy_database(src: &Path, dst: &Path, primary: bool) -> Result<()> {
    let reader = open(src)?;
    reader.busy_timeout(Duration::from_secs(5))?;
    // Pin a consistent read transaction while the live writer keeps its WAL.
    reader.execute_batch("BEGIN")?;
    if primary {
        validate_identity(&reader)?;
    }
    create_file(dst)?;
    let mut writer = Connection::open_with_flags(
        dst,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    {
        let copy = Backup::new(&reader, &mut writer)?;
        let mut last = Instant::now();
        loop {
            match copy.step(256)? {
                StepResult::Done => break,
                StepResult::More => last = Instant::now(),
                StepResult::Busy | StepResult::Locked
                    if last.elapsed() < Duration::from_secs(10) =>
                {
                    std::thread::sleep(Duration::from_millis(20))
                }
                _ => return Err("The database is busy. Retry when idle.".into()),
            }
        }
    }
    reader.execute_batch("ROLLBACK")?;
    // A snapshot must travel as a self-contained file. Do not copy WAL or SHM sidecars.
    writer.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;",
    )?;
    if primary {
        let tx = writer.transaction()?;
        clear_nonportable(&tx)?;
        tx.execute_batch("DELETE FROM sessions; DELETE FROM metadata WHERE key='setup_code'; DELETE FROM relay_settings;")?;
        let has_queues:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='browser_queues')",[],|row|row.get(0))?;
        if has_queues {
            tx.execute("DELETE FROM browser_queues", [])?;
        }
        if tx.table_exists(None, "playback_resume")? {
            tx.execute("DELETE FROM playback_resume", [])?;
        }
        {
            tx.execute("DELETE FROM instance_link WHERE state='pending'", [])?;
        }
        tx.commit()?;
    }
    verify_sqlite(&writer)?;
    drop(writer);
    File::open(dst)?.sync_all()?;
    Ok(())
}

fn file_entry(location: &Path, filename: String) -> Result<Entry> {
    let file = location.join(&filename);
    let root = if index(&filename) {
        Some(
            open(&file)?.query_row("SELECT value FROM state WHERE name='root'", [], |r| {
                r.get::<_, String>(0)
            })?,
        )
    } else {
        None
    };
    Ok(Entry {
        name: filename,
        root,
        size: regular(&file)?,
        sha256: hash(&file)?,
    })
}

fn write_manifest(target: &Path, manifest: &Manifest) -> Result<()> {
    let tmp = target.join("manifest.pending");
    let mut output = create_file(&tmp)?;
    serde_json::to_writer_pretty(&mut output, manifest)?;
    output.write_all(b"\n")?;
    output.sync_all()?;
    fs::rename(tmp, target.join(MANIFEST))?;
    File::open(target)?.sync_all()?;
    Ok(())
}

fn create(target: &Path) -> Result<Manifest> {
    let path = PathBuf::from(db::database_path());
    let id = validate_identity(&open(&path)?)?;
    let mut files = vec![(DB_NAME.to_owned(), path)];
    {
        let data = db::data_path();
        if data.try_exists()? {
            for item in fs::read_dir(data)? {
                let item = item?;
                let key = item.file_name().to_string_lossy().to_string();
                if index(&key) {
                    files.push((key, item.path()));
                }
            }
        }
        if let Some(p) = env::var_os("SOURCES_FILE").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(p);
            if regular(&path)? > 4 * 1024 * 1024 {
                return Err("Source settings file is too large".into());
            }
            let raw: Value = serde_json::from_slice(&fs::read(&path)?)?;
            if raw["version"] != 1 {
                return Err("Unknown source settings version".into());
            }
            files.push((SETTINGS.into(), path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut manifest = Manifest {
        format: 1,
        version: env!("CARGO_PKG_VERSION").into(),
        build_id: Some(env!("DOUBLEMUSIC_BUILD_ID").into()),
        server_id: id,
        service: SERVICE.into(),
        created_at: db::now(),
        files: vec![],
    };
    private_dir(target)?;
    for (filename, path) in files {
        if filename == SETTINGS {
            copy_file(&path, &target.join(&filename))?;
        } else {
            copy_database(&path, &target.join(&filename), filename == DB_NAME)?;
        }
        manifest.files.push(file_entry(target, filename)?);
    }
    write_manifest(target, &manifest)?;
    Ok(manifest)
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    regular(from)?;
    let mut output = create_file(to)?;
    io::copy(&mut File::open(from)?, &mut output)?;
    output.sync_all()?;
    Ok(())
}
fn private_dir(target: &Path) -> Result<()> {
    if !target.is_absolute() {
        return Err("Use an absolute path for a new backup or restore directory".into());
    }
    if target.try_exists()? {
        return Err("Destination already exists. Choose a new directory.".into());
    }
    fs::DirBuilder::new().mode(0o700).create(target)?;
    Ok(())
}

fn verify(source: &Path) -> Result<Manifest> {
    let path = source.join(MANIFEST);
    if !source.symlink_metadata()?.is_dir() || regular(&path)? > 8 * 1024 * 1024 {
        return Err("Invalid manifest".into());
    }
    let manifest: Manifest = serde_json::from_reader(File::open(path)?)?;
    if manifest.format != 1 || manifest.service != SERVICE || manifest.files.is_empty() {
        return Err("Unsupported backup or different service".into());
    }
    let mut keys = HashSet::new();
    for file in &manifest.files {
        let key = file.name.as_str();
        let primary = key == DB_NAME;
        if (!primary && (!(index(key) || key == SETTINGS))) || !keys.insert(key) {
            return Err("Unexpected filename in snapshot".into());
        }
        let path = source.join(key);
        if regular(&path)? != file.size || hash(&path)? != file.sha256 {
            return Err("Snapshot checksum mismatch".into());
        }
        if key == SETTINGS {
            continue;
        }
        for ext in ["-wal", "-shm", "-journal"] {
            if source
                .join(format!("{key}{ext}"))
                .symlink_metadata()
                .is_ok()
            {
                return Err("Unexpected SQLite sidecar".into());
            }
        }
        let check = open(&path)?;
        verify_sqlite(&check)?;
        if primary {
            if validate_identity(&check)? != manifest.server_id {
                return Err("Snapshot identity changed".into());
            }
            let transient: bool = check.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions) OR EXISTS(SELECT 1 FROM relay_settings)",
                [],
                |r| r.get(0),
            )?;
            if transient {
                return Err("Snapshot includes active sessions or remote settings".into());
            }
        } else {
            let root: String =
                check.query_row("SELECT value FROM state WHERE name='root'", [], |r| {
                    r.get(0)
                })?;
            if Some(&root) != file.root.as_ref() {
                return Err("Library path mismatch".into());
            }
        }
    }
    if !keys.contains(DB_NAME) {
        return Err("Missing primary database".into());
    }
    Ok(manifest)
}

fn restore(src: &Path, dst: &Path) -> Result<Manifest> {
    let manifest = verify(src)?;
    private_dir(dst)?;
    let mut completed = vec![];
    let result: Result<()> = (|| {
        // Defer the live database name until every payload is verified.
        for item in &manifest.files {
            let path = dst.join(format!("{}.pending", item.name));
            copy_file(&src.join(&item.name), &path)?;
            if regular(&path)? != item.size || hash(&path)? != item.sha256 {
                return Err("Copy changed while restoring".into());
            }
            if item.name == DB_NAME {
                // Also sanitize backups produced by older releases after
                // verifying the original bytes. Never edit the source copy.
                let mut db = Connection::open_with_flags(
                    &path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; PRAGMA trusted_schema=OFF;")?;
                let tx = db.transaction()?;
                clear_nonportable(&tx)?;
                tx.commit()?;
                verify_sqlite(&db)?;
                if validate_identity(&db)? != manifest.server_id {
                    return Err("Unexpected server identity".into());
                }
                drop(db);
                File::open(&path)?.sync_all()?;
            }
            completed.push((path, dst.join(&item.name)));
        }
        completed.sort_by_key(|(_, p)| p.ends_with(DB_NAME));
        for (temporary, final_path) in &completed {
            fs::rename(temporary, final_path)?;
        }
        File::open(dst)?.sync_all()?;
        Ok(())
    })();
    result?;
    Ok(manifest)
}

pub fn command(args: &[String]) -> Result<()> {
    let manifest=match args {
        [op,path] if op=="create"=>create(Path::new(path))?,
        [op,path] if op=="verify"=>verify(Path::new(path))?,
        [op,path,destination] if op=="restore"=>restore(Path::new(path),Path::new(destination))?,
        _=>return Err("Usage: duomusic-core backup create NEW_DIR | verify SNAPSHOT | restore SNAPSHOT NEW_DIR".into()),
    };
    println!(
        "{}",
        json!({"ok":true,"operation":args[0],"service":manifest.service,
        "serverId":manifest.server_id,"createdAt":manifest.created_at,"version":manifest.version,
        "buildId":manifest.build_id,
        "files":manifest.files.len(),"bytes":manifest.files.iter().map(|f| f.size).sum::<u64>(),
        "operatorConfig":manifest.files.iter().any(|f|f.name==SETTINGS),
        "includesMusic":false,"restoresSessions":false,"startsRemoteAccess":false})
    );
    Ok(())
}

// The web administration surface never accepts or returns a filesystem path.
// Only copies registered by this server are eligible for automatic rotation.
fn managed_path(id: &str) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if uuid::Uuid::parse_str(id)?.to_string() != id {
        return Err("Invalid snapshot ID".into());
    }
    let base = db::data_path().canonicalize()?.join("managed-backups");
    if !base.try_exists()? {
        fs::DirBuilder::new().mode(0o700).create(&base)?;
    }
    let stat = base.symlink_metadata()?;
    if !stat.is_dir() || stat.permissions().mode() & 0o077 != 0 {
        return Err("Backups require a private directory".into());
    }
    Ok(base.join(id))
}

pub(crate) struct Checked {
    pub size: u64,
    pub digest: String,
    pub created: i64,
}

pub(crate) fn snapshot(id: &str, server: &str, expected: Option<&str>) -> Option<Checked> {
    fn run(id: &str, server: &str, expected: Option<&str>) -> Result<Checked> {
        let path = managed_path(id)?;
        if expected.is_none() {
            if path.symlink_metadata().is_ok() {
                return Err("Duplicate snapshot".into());
            }
            // Don't risk exhausting the data partition with a scheduled copy.
            let space = rustix::fs::statvfs(path.parent().unwrap())?;
            let free = space.f_bavail.saturating_mul(space.f_frsize as u64);
            let mut required =
                regular(Path::new(&db::database_path()))?.saturating_add(128 * 1024 * 1024);
            for item in fs::read_dir(db::data_path())? {
                let item = item?;
                if index(&item.file_name().to_string_lossy()) {
                    required = required.saturating_add(regular(&item.path())?);
                }
            }
            if free < required {
                return Err("Insufficient space".into());
            }
            // A partial copy cannot enter the rotation or displace a verified one.
            let temp = path.with_extension("pending");
            if let Err(e) = create(&temp) {
                if temp.symlink_metadata().is_ok_and(|st| st.is_dir()) {
                    let _ = fs::remove_dir_all(&temp);
                }
                return Err(e);
            }
            fs::rename(&temp, &path)?;
        }
        let manifest = verify(&path)?;
        let digest = hash(&path.join(MANIFEST))?;
        if manifest.server_id != server || expected.is_some_and(|s| s != digest) {
            return Err("Unexpected server or manifest".into());
        }
        Ok(Checked {
            size: manifest.files.iter().map(|f| f.size).sum(),
            digest,
            created: manifest.created_at,
        })
    }
    run(id, server, expected).ok()
}

pub(crate) fn rotate_snapshot(id: &str, server: &str, digest: &str) -> bool {
    fn remove(id: &str, server: &str, digest: &str) -> Result<()> {
        let path = managed_path(id)?;
        if !path.try_exists()? {
            return Ok(());
        }
        let manifest = verify(&path)?;
        if manifest.server_id != server
            || hash(&path.join(MANIFEST))? != digest
            || fs::read_dir(&path)?.count() != manifest.files.len() + 1
        {
            return Err("Refusing to remove a changed backup".into());
        }
        for f in manifest.files {
            fs::remove_file(path.join(f.name))?;
        }
        fs::remove_file(path.join(MANIFEST))?;
        fs::remove_dir(path)?;
        Ok(())
    }
    remove(id, server, digest).is_ok()
}
