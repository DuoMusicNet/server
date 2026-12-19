use super::{Failure, Query, local::AudioFile, safe_file, tags};
use crate::{
    auth::digest,
    error::{ApiError, Result},
};
use axum::{
    body::Body,
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};
use regex::Regex;
use std::{
    collections::HashMap,
    fs,
    io::SeekFrom,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    process::Command,
    sync::{Mutex as AsyncMutex, Semaphore},
};
use tokio_util::io::ReaderStream;

#[derive(Clone, Debug)]
pub struct AudioOptions {
    pub quality: String,
    pub format: String,
    pub layout: Option<String>,
    pub spatial: Option<String>,
    /// `layout=hls`: el cliente pide la lista HLS del flujo indexado; el audio
    /// de detrás es `layout=2` y la ruta responde con el manifiesto.
    pub hls: bool,
}
impl AudioOptions {
    pub fn from_query(query: &Query) -> Result<Self> {
        let quality = query
            .get("quality")
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or("original");
        let raw_layout = query
            .get("layout")
            .filter(|s| !s.is_empty())
            .map(String::as_str);
        if !matches!(raw_layout, None | Some("1" | "2" | "hls")) {
            return Err(ApiError::invalid("Invalid audio options."));
        }
        // `layout=hls` pide la lista HLS del flujo indexado: el audio de detrás
        // es el de `layout=2` (fMP4 con sidx), así que el formato por defecto y
        // las opciones para la fuente se normalizan a ese flujo.
        let hls = raw_layout == Some("hls");
        let layout = if hls { Some("2") } else { raw_layout };
        let format = query
            .get("format")
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or(if quality == "original" && layout != Some("2") {
                "original"
            } else {
                "mp4"
            });
        if !matches!(quality, "original" | "320" | "192" | "128")
            || !matches!(format, "original" | "mp3" | "mp4")
            || (format == "original" && quality != "original")
        {
            return Err(ApiError::invalid("Invalid audio options."));
        }
        let spatial = query.get("spatial").filter(|s| !s.is_empty()).cloned();
        if spatial.as_ref().is_some_and(|s| s.len() > 32) {
            return Err(ApiError::invalid("Invalid spatial option."));
        }
        Ok(Self {
            quality: quality.into(),
            format: format.into(),
            layout: layout.map(String::from),
            spatial,
            hls,
        })
    }
    pub fn params(&self) -> Vec<(&str, &str)> {
        let mut values = vec![
            ("quality", self.quality.as_str()),
            ("format", self.format.as_str()),
        ];
        if let Some(layout) = &self.layout {
            values.push(("layout", layout))
        }
        if let Some(spatial) = &self.spatial {
            values.push(("spatial", spatial))
        }
        values
    }
    pub fn codec<'a>(&self, original: &'a str) -> (&'a str, &'static str) {
        if self.format == "original" {
            (original, "direct")
        } else if self.quality == "original"
            && self.format == "mp4"
            && matches!(original, "aac" | "flac" | "alac" | "opus")
        {
            (original, "remux")
        } else if self.format == "mp3" {
            ("mp3", "transcode")
        } else {
            ("aac", "transcode")
        }
    }
}

fn mime(path: &Path) -> &'static str {
    match tags::extension(path).as_str() {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" | "m4b" | "mp4" | "alac" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "aiff" | "aif" => "audio/aiff",
        "wma" => "audio/x-ms-wma",
        "wv" => "audio/x-wavpack",
        "ape" => "audio/x-ape",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let (a, b) = value.strip_prefix("bytes=")?.split_once('-')?;
    if !a.bytes().chain(b.bytes()).all(|v| v.is_ascii_digit()) {
        return None;
    }
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        return (n > 0).then(|| (size.saturating_sub(n), size - 1));
    }
    let from = a.parse::<u64>().ok()?;
    let to = if b.is_empty() {
        size - 1
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    (from <= to && from < size).then_some((from, to))
}

fn header<'a>(h: &'a HeaderMap, key: &str) -> Result<&'a str> {
    h.get(key)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::invalid("Invalid header."))
}

async fn serve(
    mut file: File,
    content_type: &str,
    head: bool,
    headers: &HeaderMap,
    public: bool,
) -> Result<Response> {
    let stat = file.metadata().await.map_err(|_| ApiError::missing())?;
    let size = stat.len();
    let etag = format!("\"{}\"", &digest(&super::scan::stamp(&stat))[..32]);
    let modified = UNIX_EPOCH + Duration::from_secs(stat.mtime().max(0) as u64);
    let mut res = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, &etag)
        .header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified))
        .header(
            header::CACHE_CONTROL,
            if public {
                "public, max-age=300"
            } else {
                "private, no-store"
            },
        );
    let unchanged = |s: &str| httpdate::parse_http_date(s).is_ok_and(|d| d >= modified);
    let none_match = header(headers, "if-none-match").ok();
    if none_match.is_some_and(|v| {
        v.split(',')
            .map(str::trim)
            .any(|s| s == "*" || s.trim_start_matches("W/") == etag)
    }) || (none_match.is_none() && header(headers, "if-modified-since").is_ok_and(unchanged))
    {
        return Ok(res
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .unwrap());
    }
    let mut length = size;
    if headers.contains_key("range")
        && header(headers, "if-range").map_or(true, |v| v == etag || unchanged(v))
    {
        let Some((from, to)) = range(header(headers, "range")?, size) else {
            return Ok(res
                .status(416)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .header(header::CONTENT_LENGTH, "0")
                .body(Body::empty())
                .unwrap());
        };
        length = to - from + 1;
        res = res
            .status(206)
            .header(header::CONTENT_RANGE, format!("bytes {from}-{to}/{size}"));
        if from > 0 && !head {
            file.seek(SeekFrom::Start(from))
                .await
                .map_err(|_| ApiError::missing())?;
        }
    }
    let body = if head || length == 0 {
        Body::empty()
    } else {
        Body::from_stream(ReaderStream::with_capacity(file.take(length), 64 * 1024))
    };
    Ok(res
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .unwrap())
}

#[derive(Default)]
struct Cache {
    used: u64,
    files: HashMap<PathBuf, (u64, SystemTime)>,
    pending: HashMap<PathBuf, Weak<AsyncMutex<()>>>,
}
pub struct Media {
    root: PathBuf,
    limit: u64,
    work: Semaphore,
    cache: Mutex<Cache>,
}
fn busy() -> ApiError {
    ApiError::new(503, "MEDIA_BUSY")
}
fn failed() -> ApiError {
    ApiError::new(422, "MEDIA_PROCESS_FAILED")
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Media {
    pub fn new(data: &Path) -> std::result::Result<Self, Failure> {
        let limit = std::env::var("CACHE_MAX_MB")
            .unwrap_or_else(|_| "2048".into())
            .parse::<f64>()?;
        if !limit.is_finite() || limit < 0.0 {
            return Err("Invalid CACHE_MAX_MB".into());
        }
        let root = data.join("cache");
        fs::create_dir_all(&root)?;
        let mut cache = Cache::default();
        for entry in fs::read_dir(&root)? {
            let f = entry?;
            if !f.file_type()?.is_file() {
                continue;
            }
            let path = f.path();
            let name = f.file_name().to_string_lossy().to_string();
            if !name
                .get(..64)
                .is_some_and(|v| v.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                continue;
            }
            if name.ends_with(".tmp")
                && name.get(64..65) == Some("-")
                && name
                    .get(65..101)
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
                && name.len() == 105
            {
                let _ = fs::remove_file(path);
                continue;
            }
            if !matches!(name.get(64..), Some(".mp3" | ".mp4" | ".jpg")) {
                continue;
            }
            let stat = f.metadata()?;
            cache.used += stat.len();
            cache
                .files
                .insert(path, (stat.len(), stat.accessed().unwrap_or(UNIX_EPOCH)));
        }
        Ok(Self {
            root,
            limit: (limit * 1048576.) as u64,
            cache: Mutex::new(cache),
            work: Semaphore::new(2),
        })
    }

    pub fn stats(&self) -> serde_json::Value {
        let c = self.cache.lock().unwrap();
        serde_json::json!({"usedBytes":c.used,"limitBytes":self.limit,"files":c.files.len(),
            "conversions":2-self.work.available_permits()})
    }

    /// Only remove files we own. A running conversion or reader keeps its
    /// handle, even if its underlying cache file is later unlinked on Unix.
    pub async fn clear(self: &Arc<Self>) -> Result<serde_json::Value> {
        let media = self.clone();
        tokio::task::spawn_blocking(move||{
            let candidates=media.cache.lock().unwrap().files.keys().cloned().collect::<Vec<_>>();
            let mut freed=0;
            let mut removed=0;
            let mut skipped=0;
            for path in candidates {
                let mut c=media.cache.lock().unwrap();
                if c.pending.get(&path).is_some_and(|k|k.strong_count()>0) {
                    skipped+=1;
                    continue
                }
                let Some(&(size,_))=c.files.get(&path) else { continue };
                match fs::remove_file(&path) {
                    Ok(())=>{removed+=1;freed+=size;},
                    Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
                    Err(_)=>{skipped+=1;continue}
                }
                c.files.remove(&path);
                c.used-=size;
            }
            serde_json::json!({"freedBytes":freed,"removed":removed,"skipped":skipped,"cache":media.stats()})
        }).await.map_err(|_|failed())
    }

    async fn cached(
        &self,
        key: &str,
        ext: &str,
        mut command: Command,
        background: bool,
    ) -> Result<File> {
        let path = self.root.join(format!("{key}.{ext}"));
        let lock = {
            let mut state = self.cache.lock().unwrap();
            state.pending.retain(|_, lock| lock.strong_count() != 0);
            if let Some(existing) = state.pending.get(&path).and_then(Weak::upgrade) {
                existing
            } else {
                if state.pending.len() >= 34 && !state.files.contains_key(&path) {
                    return Err(busy());
                }
                let lock = Arc::new(AsyncMutex::new(()));
                state.pending.insert(path.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let _key = lock.lock().await;
        if let Ok(file) = File::open(&path).await {
            if let Some(f) = self.cache.lock().unwrap().files.get_mut(&path) {
                f.1 = SystemTime::now();
            }
            return Ok(file);
        }
        // A speculative conversion may start only if both slots are free.
        // Release one immediately so an interactive request can always run.
        let _work = if background {
            let mut permit = self.work.try_acquire_many(2).map_err(|_| busy())?;
            drop(permit.split(1));
            permit
        } else {
            self.work.acquire().await.map_err(|_| busy())?
        };
        let temp = Temporary(
            self.root
                .join(format!("{}-{}.tmp", key, uuid::Uuid::new_v4())),
        );
        let status = tokio::time::timeout(
            Duration::from_secs(240),
            command
                .arg(&temp.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .map_err(|_| busy())?
        .map_err(|_| failed())?;
        if !status.success() {
            return Err(failed());
        }
        let file = File::open(&temp.0).await.map_err(|_| failed())?;
        let size = file.metadata().await.map_err(|_| failed())?.len();
        if size == 0 {
            return Err(failed());
        }
        tokio::fs::rename(&temp.0, &path)
            .await
            .map_err(|_| failed())?;
        let expired = {
            let mut state = self.cache.lock().unwrap();
            if let Some((old, _)) = state.files.insert(path.clone(), (size, SystemTime::now())) {
                state.used -= old;
            }
            state.used += size;
            let mut expired = vec![];
            if state.used > self.limit {
                let mut candidates = state
                    .files
                    .iter()
                    .filter(|(p, _)| state.pending.get(*p).is_none_or(|k| k.strong_count() == 0))
                    .map(|(p, &(len, t))| (t, p.clone(), len))
                    .collect::<Vec<_>>();
                candidates.sort_unstable_by_key(|x| x.0);
                for (_, p, len) in candidates {
                    if state.used <= self.limit {
                        break;
                    }
                    state.files.remove(&p);
                    state.used -= len;
                    expired.push(p);
                }
            }
            expired
        };
        for p in expired {
            let _ = tokio::fs::remove_file(p).await;
        }
        Ok(file)
    }

    pub async fn audio(
        &self,
        source: AudioFile,
        method: &Method,
        headers: &HeaderMap,
        options: AudioOptions,
        convert: bool,
        background: bool,
    ) -> Result<Response> {
        let duration = source.track["duration"].to_string();
        let (file, ty, codec, delivery, bitrate, rate) = self
            .audio_file(source, options, convert, background)
            .await?;
        let mut res = serve(file, ty, *method == Method::HEAD, headers, false).await?;
        for (k, v) in [
            ("x-audio-codec", codec.to_owned()),
            ("x-audio-bitrate", bitrate.to_string()),
            ("x-audio-sample-rate", rate.to_string()),
            ("x-audio-duration", duration),
            ("x-audio-delivery", delivery.to_owned()),
        ] {
            if let Ok(val) = v.parse() {
                res.headers_mut().insert(k, val);
            }
        }
        Ok(res)
    }

    /// Prepara (o reutiliza del caché) el fichero servible para las opciones
    /// pedidas. La lista HLS de `layout=hls` lo usa para leer el `sidx`.
    pub async fn audio_file(
        &self,
        source: AudioFile,
        options: AudioOptions,
        convert: bool,
        background: bool,
    ) -> Result<(tokio::fs::File, &'static str, String, String, u64, u64)> {
        let path = checked(&source.root, &source.path).await?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|_| ApiError::missing())?;
        let original = source.track["codec"].as_str().unwrap_or_default();
        let (codec, delivery) = options.codec(original);
        if delivery == "transcode" && !convert {
            return Err(ApiError::new(403, "TRANSCODE_FORBIDDEN"));
        }
        let mut bitrate = source.track["bitrate"].as_u64().unwrap_or(0);
        let mut rate = source.track["sampleRate"].as_u64().unwrap_or(0);
        let (file, ty) = if delivery == "direct" {
            (
                File::open(&path).await.map_err(|_| ApiError::missing())?,
                mime(&path),
            )
        } else {
            let mut cmd = ffmpeg(&path);
            cmd.args([
                "-map",
                "0:a:0",
                "-vn",
                "-map_metadata",
                "-1",
                "-threads",
                "1",
            ]);
            if delivery == "remux" {
                cmd.args(["-c:a", "copy", "-strict", "-2"]);
            } else {
                rate = 48000;
                bitrate = options.quality.parse().unwrap_or(320);
                cmd.args([
                    "-c:a",
                    if codec == "mp3" { "libmp3lame" } else { "aac" },
                    "-b:a",
                    &format!("{bitrate}k"),
                    "-ac",
                    "2",
                    "-ar",
                    "48000",
                ]);
            }
            let ty = if options.format == "mp3" {
                cmd.args(["-f", "mp3"]);
                "audio/mpeg"
            } else {
                cmd.args([
                    "-movflags",
                    "+frag_keyframe+empty_moov+default_base_moof+global_sidx",
                    "-frag_duration",
                    "6000000",
                    "-f",
                    "mp4",
                ]);
                "audio/mp4"
            };
            let key = digest(&format!(
                "audio-v2:{}:{}:{}:{}",
                source.track["id"],
                super::scan::stamp(&meta),
                options.quality,
                options.format
            ));
            (
                self.cached(&key, &options.format, cmd, background).await?,
                ty,
            )
        };
        Ok((
            file,
            ty,
            codec.to_owned(),
            delivery.to_owned(),
            bitrate,
            rate,
        ))
    }
    pub async fn artwork(
        &self,
        source: AudioFile,
        head: bool,
        headers: &HeaderMap,
        public: bool,
    ) -> Result<Response> {
        if !source.cover.is_empty() {
            let file = checked(&source.root, &source.cover).await?;
            return serve(
                File::open(&file).await.map_err(|_| ApiError::missing())?,
                mime(&file),
                head,
                headers,
                public,
            )
            .await;
        }
        if !source.embedded {
            return Err(ApiError::missing());
        }
        let audio = checked(&source.root, &source.path).await?;
        let meta = tokio::fs::metadata(&audio)
            .await
            .map_err(|_| ApiError::missing())?;
        let key = digest(&format!(
            "art-v2:{}:{}",
            source.track["id"],
            super::scan::stamp(&meta)
        ));
        let mut cmd = ffmpeg(&audio);
        cmd.args([
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-vf",
            "scale=800:800:force_original_aspect_ratio=decrease",
            "-f",
            "image2",
            "-c:v",
            "mjpeg",
        ]);
        serve(
            self.cached(&key, "jpg", cmd, false).await?,
            "image/jpeg",
            head,
            headers,
            public,
        )
        .await
    }
}

fn ffmpeg(path: &Path) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-protocol_whitelist",
        "file,pipe",
        "-format_whitelist",
        tags::FORMATS,
        "-i",
    ])
    .arg(path);
    cmd
}
async fn checked(root: &Path, rel: &str) -> Result<PathBuf> {
    let root = root.to_path_buf();
    let rel = rel.to_owned();
    tokio::task::spawn_blocking(move || safe_file(&root, &rel))
        .await
        .map_err(|_| ApiError::missing())?
        .map_err(|_| ApiError::missing())
}

const LYRIC_LIMIT: u64 = 2 * 1024 * 1024;
pub async fn lyrics(source: AudioFile) -> Result<Option<String>> {
    let audio = checked(&source.root, &source.path).await?;
    let duration = source.track["duration"].as_f64().unwrap_or(0.);
    for ext in ["ttml", "lrc", "txt"] {
        let path = audio.with_extension(ext);
        let Ok(rel) = path.strip_prefix(&source.root) else {
            continue;
        };
        let Ok(path) = checked(&source.root, &rel.to_string_lossy()).await else {
            continue;
        };
        let Ok(f) = File::open(path).await else {
            continue;
        };
        let mut data = Vec::new();
        if f.take(LYRIC_LIMIT + 1)
            .read_to_end(&mut data)
            .await
            .is_err()
            || data.len() as u64 > LYRIC_LIMIT
        {
            continue;
        }
        let text = String::from_utf8_lossy(&data);
        return Ok(Some(if ext == "ttml" {
            text.into_owned()
        } else {
            ttml(&text, ext == "lrc", duration)
        }));
    }
    Ok(None)
}
pub(super) fn module_lyrics(input: String, seconds: f64) -> String {
    static TIMED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[[0-9]{1,6}:[0-9]{1,2}(?:\.\d{1,6})?\]").unwrap());
    let text = input.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with('<') {
        return input;
    }
    let timed = TIMED.is_match(text);
    ttml(
        text,
        timed,
        if seconds > 0. && seconds <= 86400. {
            seconds
        } else {
            86400.
        },
    )
}
fn ttml(text: &str, timed: bool, duration: f64) -> String {
    static TIME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[([0-9]{1,6}):([0-9]{1,2})(?:\.(\d{1,6}))?\]").unwrap());
    static OFFSET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\[offset:([+-]?[0-9]{1,10})\]").unwrap());
    let offset = OFFSET
        .captures(text)
        .and_then(|c| c[1].parse::<f64>().ok())
        .unwrap_or_default()
        / 1000.;
    let mut lines = Vec::new();
    let mut remaining = LYRIC_LIMIT as usize - 256;
    // A single LRC line can repeat the entire lyric for many timestamps.
    // Charge for the escaped text and markup before duplicating it.
    for line in text.lines() {
        let raw = if timed {
            TIME.replace_all(line, "")
        } else {
            line.into()
        };
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let escaped = raw
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;");
        let cost = escaped.len() + 96;
        if cost > remaining {
            break;
        }
        if timed {
            for c in TIME.captures_iter(line) {
                if cost > remaining {
                    break;
                }
                remaining -= cost;
                let secs = c[1].parse::<f64>().unwrap_or_default() * 60.
                    + c[2].parse::<f64>().unwrap_or_default()
                    + c.get(3)
                        .and_then(|s| format!("0.{}", s.as_str()).parse::<f64>().ok())
                        .unwrap_or_default()
                    + offset;
                lines.push((secs.max(0.), escaped.clone()));
            }
        } else {
            remaining -= cost;
            lines.push((0., escaped))
        }
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div>",
    );
    for (i, (start, text)) in lines.iter().enumerate() {
        if timed {
            let end = lines
                .get(i + 1)
                .map(|p| p.0)
                .unwrap_or(duration)
                .max(*start);
            out += &format!("<p begin=\"{start}s\" end=\"{end}s\">");
        } else {
            out += "<p>"
        }
        out += text;
        out += "</p>";
    }
    out += "</div></body></tt>";
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranges() {
        assert_eq!(range("bytes=1-7", 5), Some((1, 4)));
        assert_eq!(range("bytes=-2", 5), Some((3, 4)));
        for s in [
            "bytes=1-0",
            "bytes=-0",
            "bytes=-",
            "bytes=0-1,2-3",
            "bytes=+1-",
            "bytes=3-2",
            "bytes=5-",
        ] {
            assert_eq!(range(s, 5), None);
        }
    }
    #[test]
    fn repeated_timestamps_cannot_expand_without_limit() {
        let line = format!("{}{}", "[00:02]".repeat(2000), "long".repeat(2000));
        let out = ttml(&line, true, 4.);
        assert!(out.len() <= LYRIC_LIMIT as usize);
        assert!(out.ends_with("</tt>"));
    }
    #[test]
    fn lines() {
        let doc = ttml(
            "[offset:100]\n[00:00.00]First & line\n[00:04][00:08]Chorus",
            true,
            12.,
        );
        assert!(doc.contains("begin=\"0.1s\""));
        assert!(doc.contains("begin=\"8.1s\""));
        assert!(doc.contains("&amp;"));
        assert!(!ttml("Line < one", false, 0.).contains("begin="));
    }
}
