//! Owner-only, bounded uploads. No caller supplies a directory or a temporary
//! filename. The final operation is a same-directory hard link which cannot
//! replace an existing entry even when two uploads finish simultaneously.
use super::{
    Local, Registry,
    folders::{storage_error, valid_leaf},
    tags,
};
use crate::error::{ApiError, Result};
use axum::body::Bytes;
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, Mode, OFlags},
    io::Errno,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::FileExt,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};
use unicode_normalization::UnicodeNormalization;

pub const MAX_FILE_SIZE: u64 = 512 * 1024 * 1024;
pub use duomusic_protocol::uploads::CHUNK_SIZE;
const RESERVE: u64 = 256 * 1024 * 1024;
const MAX_PENDING: usize = 4;
const TTL: Duration = Duration::from_secs(10 * 60);
fn expired() -> ApiError {
    ApiError::new(410, "UPLOAD_EXPIRED")
}
fn exists() -> ApiError {
    ApiError::new(409, "FILE_EXISTS")
}
fn changed() -> ApiError {
    ApiError::new(409, "FOLDER_UNAVAILABLE")
}
fn invalid() -> ApiError {
    ApiError::new(400, "INVALID_UPLOAD")
}
fn unavailable() -> ApiError {
    ApiError::new(409, "LIBRARY_NOT_WRITABLE")
}

pub(crate) use duomusic_protocol::uploads::{Action, action};
fn check_room(dir: &OwnedFd, bytes: u64) -> Result<()> {
    let v = fs::fstatvfs(dir).map_err(storage_error)?;
    let free = v.f_bavail.saturating_mul(v.f_frsize);
    if free < bytes.saturating_add(RESERVE) {
        return Err(ApiError::new(507, "LIBRARY_SPACE_LOW"));
    }
    Ok(())
}

pub(super) struct Pending {
    pub library: Arc<Local>,
    pub(super) session: String,
    name: String,
    size: u64,
    received: u64,
    dir: OwnedFd,
    temp: Option<String>,
    file: File,
    touched: Instant,
}
impl Pending {
    fn temporary(dir: &OwnedFd) -> Result<(File, Option<String>)> {
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mode = Mode::from_raw_mode(0o600);
        // On Linux an unnamed file disappears on a crash as well as on
        // cancellation. Older filesystems and macOS use an exclusive name.
        #[cfg(target_os = "linux")]
        if let Ok(fd) = fs::openat(dir, ".", flags | OFlags::TMPFILE, mode) {
            return Ok((File::from(fd), None));
        }
        let temp = format!(".duomusic-{}.part", uuid::Uuid::new_v4().simple());
        let fd = fs::openat(
            dir,
            temp.as_str(),
            flags | OFlags::CREATE | OFlags::EXCL,
            mode,
        )
        .map_err(storage_error)?;
        Ok((File::from(fd), Some(temp)))
    }
    fn same_temp(&self) -> bool {
        let Some(temp) = &self.temp else {
            return false;
        };
        let Ok(reference) = fs::fstat(&self.file) else {
            return false;
        };
        fs::statat(&self.dir, temp.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|s| s.st_dev == reference.st_dev && s.st_ino == reference.st_ino)
    }
    fn append(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty()
            || bytes.len() > CHUNK_SIZE
            || offset > self.received
            || offset + bytes.len() as u64 > self.size
        {
            return Err(invalid());
        }
        if offset < self.received {
            // A lost acknowledgement permits an exact retry, never a rewrite.
            if offset + bytes.len() as u64 != self.received {
                return Err(invalid());
            }
            let mut last = vec![0; bytes.len()];
            self.file
                .read_exact_at(&mut last, offset)
                .map_err(|_| unavailable())?;
            if last != bytes {
                return Err(invalid());
            }
        } else {
            check_room(&self.dir, bytes.len() as u64)?;
            self.file
                .write_all_at(bytes, offset)
                .map_err(|_| unavailable())?;
            self.received += bytes.len() as u64;
        }
        self.touched = Instant::now();
        Ok(())
    }
    pub fn publish(&self, dir: &OwnedFd) -> Result<Value> {
        let current = fs::fstat(dir).map_err(storage_error)?;
        let original = fs::fstat(&self.dir).map_err(storage_error)?;
        let file = fs::fstat(&self.file).map_err(storage_error)?;
        if current.st_dev != original.st_dev
            || current.st_ino != original.st_ino
            || (self.temp.is_some() && !self.same_temp())
            || file.st_size as u64 != self.size
            || file.st_nlink != if self.temp.is_some() { 1 } else { 0 }
        {
            return Err(changed());
        }
        let link = match self.temp.as_deref() {
            Some(temp) => fs::linkat(&self.dir, temp, dir, self.name.as_str(), AtFlags::empty()),
            #[cfg(target_os = "linux")]
            None => {
                use std::os::fd::AsRawFd;
                let path = format!("/proc/self/fd/{}", self.file.as_raw_fd());
                fs::linkat(
                    fs::CWD,
                    path.as_str(),
                    dir,
                    self.name.as_str(),
                    AtFlags::SYMLINK_FOLLOW,
                )
            }
            #[cfg(not(target_os = "linux"))]
            None => return Err(unavailable()),
        };
        link.map_err(|e| {
            if e == Errno::EXIST {
                exists()
            } else {
                storage_error(e)
            }
        })?;
        Ok(json!({"complete":true,"received":self.size,"name":self.name,"source":self.library.id}))
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(temp) = &self.temp
            && self.same_temp()
        {
            let _ = fs::unlinkat(&self.dir, temp.as_str(), AtFlags::empty());
        }
    }
}

type Staging = Arc<Mutex<HashMap<String, Pending>>>;
pub(crate) struct Uploads {
    files: Staging,
    // Limit probes even when several browser tabs finish large files at once.
    probes: Arc<tokio::sync::Semaphore>,
}
impl Uploads {
    pub fn new() -> Self {
        let files: Staging = Arc::default();
        let weak = Arc::downgrade(&files);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(files) = weak.upgrade() else { break };
                files
                    .lock()
                    .unwrap()
                    .retain(|_, v| v.touched.elapsed() < TTL);
            }
        });
        Self {
            files,
            probes: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }
    pub(super) fn pending_for(&self, library: &Local) -> bool {
        self.files
            .lock()
            .unwrap()
            .values()
            .any(|item| item.library.id == library.id && item.touched.elapsed() < TTL)
    }
    pub fn cancel(&self, session: &str, id: &str) -> Result<Value> {
        let mut files = self.files.lock().unwrap();
        if files.get(id).is_none_or(|u| u.session != session) {
            return Err(expired());
        }
        files.remove(id);
        Ok(json!({"cancelled":true}))
    }
}

impl Registry {
    pub async fn start_upload(self: &Arc<Self>, session: String, body: Value) -> Result<Value> {
        let size = body["size"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(invalid)?;
        if size > MAX_FILE_SIZE {
            return Err(ApiError::new(413, "FILE_TOO_LARGE"));
        }
        let source = body["source"].as_str().ok_or_else(invalid)?;
        let library = self.upload_target(source)?;
        let name = body["name"]
            .as_str()
            .ok_or_else(invalid)?
            .nfc()
            .collect::<String>();
        if !valid_leaf(&name) || !tags::audio(&tags::extension(Path::new(&name))) {
            return Err(ApiError::new(400, "UNSUPPORTED_AUDIO"));
        }
        let registry = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut files = registry.uploads.files.lock().unwrap();
            files.retain(|_, v| v.touched.elapsed() < TTL);
            if files.len() >= MAX_PENDING {
                return Err(ApiError::new(429, "UPLOAD_BUSY"));
            }
            if files
                .values()
                .any(|u| u.library.root() == library.root() && u.name == name)
            {
                return Err(exists());
            }
            if library.relocating() {
                return Err(ApiError::new(409, "LIBRARY_RELOCATING"));
            }
            let dir = registry.upload_directory(&library, true)?;
            match fs::statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err(exists()),
                Err(Errno::NOENT) => {}
                Err(e) => return Err(storage_error(e)),
            }
            let reserved = files
                .values()
                .fold(size, |n, v| n.saturating_add(v.size - v.received));
            check_room(&dir, reserved)?;
            let id = uuid::Uuid::new_v4().simple().to_string();
            let (file, temp) = Pending::temporary(&dir)?;
            files.insert(
                id.clone(),
                Pending {
                    session,
                    name,
                    library,
                    size,
                    dir,
                    temp,
                    file,
                    received: 0,
                    touched: Instant::now(),
                },
            );
            Ok(json!({"id":id,"chunkSize":CHUNK_SIZE,"received":0}))
        })
        .await
        .map_err(|_| unavailable())?
    }

    pub async fn upload_chunk(
        self: &Arc<Self>,
        session: String,
        id: String,
        offset: u64,
        bytes: Bytes,
    ) -> Result<Value> {
        let registry = self.clone();
        let (received, complete) = tokio::task::spawn_blocking(move || {
            let mut files = registry.uploads.files.lock().unwrap();
            let upload = files
                .get_mut(&id)
                .filter(|v| v.session == session && v.touched.elapsed() < TTL)
                .ok_or_else(expired)?;
            if !registry
                .upload_target(&upload.library.id)
                .is_ok_and(|l| Arc::ptr_eq(&l, &upload.library))
            {
                files.remove(&id);
                return Err(changed());
            }
            upload.append(offset, &bytes)?;
            let received = upload.received;
            let complete = if received == upload.size {
                files.remove(&id)
            } else {
                None
            };
            drop(files);
            if let Some(upload) = &complete {
                upload.file.sync_all().map_err(|_| unavailable())?;
            }
            Ok((received, complete))
        })
        .await
        .map_err(|_| unavailable())??;
        let Some(upload) = complete else {
            return Ok(json!({"complete":false,"received":received}));
        };
        let _slot = self
            .uploads
            .probes
            .try_acquire()
            .map_err(|_| ApiError::new(429, "UPLOAD_BUSY"))?;
        validate_audio(&upload.file, &upload.name).await?;
        self.publish_upload(upload).await
    }
}

// Probe the already-open file. The caller cannot supply a URL or an ffprobe argument.
// Only a real audio stream and optional embedded artwork are accepted.
async fn validate_audio(file: &File, name: &str) -> Result<()> {
    let reject = || ApiError::new(422, "INVALID_AUDIO");
    let mut probe=Command::new("ffprobe")
        .args(["-v","error","-protocol_whitelist","file,pipe","-format_whitelist",tags::FORMATS,
            "-show_entries","stream=codec_type,codec_name,sample_rate:stream_disposition=attached_pic:format=format_name,duration",
            "-of","json","/dev/fd/0"])
        .stdin(Stdio::from(file.try_clone().map_err(|_|unavailable())?))
        .stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()
        .map_err(|_|ApiError::new(503,"AUDIO_PROBE_UNAVAILABLE"))?;
    let mut buf = Vec::new();
    let result = timeout(Duration::from_secs(15), async {
        probe
            .stdout
            .take()?
            .take(131073)
            .read_to_end(&mut buf)
            .await
            .ok()?;
        if buf.len() > 131072 {
            return None;
        }
        probe.wait().await.ok()
    })
    .await;
    if !matches!(result,Ok(Some(s)) if s.success()) {
        return Err(reject());
    }
    let data: Value = serde_json::from_slice(&buf).map_err(|_| reject())?;
    let streams = data["streams"].as_array().ok_or_else(reject)?;
    if streams
        .iter()
        .any(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
    {
        return Err(reject());
    }
    let audio = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .ok_or_else(reject)?;
    let rate = audio["sample_rate"]
        .as_str()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_default();
    let codec = audio["codec_name"].as_str().unwrap_or("");
    let format = data["format"]["format_name"].as_str().unwrap_or("");
    let ext = tags::extension(Path::new(name));
    let correct = match ext.as_str() {
        "mp3" | "flac" | "aac" | "ape" | "wav" => format == ext,
        "m4a" | "alac" | "m4b" => format.split(',').any(|v| v == "mov"),
        "opus" | "ogg" => format == "ogg",
        "aiff" | "aif" => format == "aiff",
        "wma" => format == "asf",
        "wv" => format == "wv",
        _ => false,
    };
    if rate == 0 || codec.is_empty() || !correct {
        return Err(reject());
    }
    Ok(())
}
