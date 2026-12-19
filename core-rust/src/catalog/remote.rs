//! /module/v1 is a transport boundary, not a way to load provider code into
//! the server. Node add-ons and other HTTP services use the exact same API.
use super::{Failure, Page, artwork_url, media::AudioOptions};
use crate::error::{ApiError, Result};
use axum::{
    body::Body,
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

mod extensions;
pub(super) const EXTENSIONS: [&str; 5] = [
    "requests",
    "metadata",
    "translation",
    "recommendations",
    "imports",
];
const MANIFEST_KEYS: [&str; 5] = ["browse", "search", "audio", "artwork", "lyrics"];
fn invalid() -> ApiError {
    ApiError::new(502, "SOURCE_INVALID_RESPONSE")
}
fn unavailable() -> ApiError {
    ApiError::new(503, "SOURCE_UNAVAILABLE")
}
fn status_error(s: StatusCode) -> ApiError {
    match s.as_u16() {
        404 => ApiError::missing(),
        422 => ApiError::new(422, "AUDIO_NOT_SUPPORTED"),
        _ => unavailable(),
    }
}

pub struct Remote {
    id: String,
    origin: String,
    token: String,
    http: reqwest::Client,
    manifest: Mutex<Option<(Instant, Result<Value>)>>,
    version: AtomicU64,
    approved: Option<Value>,
    changed: Option<tokio::sync::watch::Sender<()>>,
    summaries: Mutex<HashMap<String, (Instant, Value)>>,
    slots: Arc<Semaphore>,
    timeout: Duration,
}
impl Remote {
    pub fn new(
        id: String,
        origin: &str,
        token: String,
        timeout_ms: u64,
    ) -> std::result::Result<Self, Failure> {
        let target = url::Url::parse(origin)?;
        if !matches!(target.scheme(), "http" | "https")
            || target.host_str().is_none()
            || target.path() != "/"
            || !target.username().is_empty()
            || target.password().is_some()
            || target.query().is_some()
            || target.fragment().is_some()
        {
            return Err("Invalid HTTP module origin".into());
        }
        if !(16..=512).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
        {
            return Err("Invalid module token".into());
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self {
            id,
            origin: target.origin().ascii_serialization(),
            token,
            http,
            manifest: Mutex::new(None),
            version: AtomicU64::new(0),
            approved: None,
            changed: None,
            summaries: Mutex::new(HashMap::new()),
            slots: Arc::new(Semaphore::new(12)),
            timeout: Duration::from_millis(timeout_ms.clamp(1, 15000)),
        })
    }
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}/module/v1{path}", self.origin))
            .bearer_auth(&self.token)
            .header(header::ACCEPT_ENCODING, "identity")
    }
    async fn permit(&self) -> Result<OwnedSemaphorePermit> {
        tokio::time::timeout(Duration::from_secs(2), self.slots.clone().acquire_owned())
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())
    }
    async fn bytes(
        &self,
        path: &str,
        query: &[(&str, &str)],
        limit: usize,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>> {
        let _slot = self.permit().await?;
        let res = self
            .request(Method::GET, path)
            .query(query)
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| unavailable())?;
        self.read_response(res, path, limit).await
    }
    async fn read_response(
        &self,
        res: reqwest::Response,
        path: &str,
        limit: usize,
    ) -> Result<Option<Vec<u8>>> {
        if res.status() == 204 {
            return Ok(None);
        }
        if path == "/" && matches!(res.status().as_u16(), 401 | 403) {
            return Err(ApiError::new(503, "SOURCE_CREDENTIALS_REJECTED"));
        }
        if !res.status().is_success() {
            return Err(status_error(res.status()));
        }
        if res.content_length().is_some_and(|n| n > limit as u64) {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let part = chunk.map_err(|_| unavailable())?;
            if bytes.len() + part.len() > limit {
                return Err(invalid());
            }
            bytes.extend_from_slice(&part);
        }
        Ok(Some(bytes))
    }
    pub fn permissions(mut self, approved: Option<&Value>) -> Self {
        self.approved = approved.cloned();
        self
    }
    pub fn notify(mut self, changed: tokio::sync::watch::Sender<()>) -> Self {
        self.changed = Some(changed);
        self
    }
    /// Last completed probe, without a network request or waiting behind one.
    pub(super) fn health(&self) -> Option<Value> {
        let manifest = self.manifest.try_lock().ok()?;
        let (at, result) = manifest.as_ref()?;
        Some(
            json!({"ageSeconds":at.elapsed().as_secs(),"available":result.is_ok(),
            "issue":result.as_ref().err().map(|e|e.code.as_str())}),
        )
    }
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }
    pub async fn capabilities(&self, refresh: bool) -> Result<Value> {
        let requested = Instant::now();
        let mut cache = self.manifest.lock().await;
        if let Some((at, data)) = &*cache
            && (*at >= requested
                || (!refresh && data.is_ok() && at.elapsed() < Duration::from_secs(30)))
        {
            return data.clone();
        }
        let next = self.fetch_manifest().await;
        if cache
            .as_ref()
            .is_some_and(|(_, old)| old.as_ref().ok() != next.as_ref().ok())
        {
            self.version.fetch_add(1, Ordering::Release);
            if let Some(changed) = &self.changed {
                changed.send_replace(());
            }
        }
        *cache = Some((Instant::now(), next.clone()));
        next
    }
    async fn fetch_manifest(&self) -> Result<Value> {
        let bytes = self
            .bytes("/", &[], 16384, self.timeout.min(Duration::from_secs(5)))
            .await?
            .ok_or_else(invalid)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if value["apiVersion"] != 1 || text(&value["name"]).is_empty() {
            return Err(invalid());
        }
        let mut caps = json!({});
        for key in MANIFEST_KEYS {
            caps[key] = json!(value["capabilities"][key].as_bool().ok_or_else(invalid)?);
        }
        caps["download"] =
            json!(caps["audio"] == true && value["capabilities"]["download"] == true);
        for key in EXTENSIONS {
            if let Some(value) = value["capabilities"].get(key) {
                caps[key] = json!(value.as_bool().ok_or_else(invalid)?);
            }
        }
        if let Some(approved) = &self.approved {
            let permits = approved.as_array().ok_or_else(invalid)?;
            if caps
                .as_object()
                .ok_or_else(invalid)?
                .iter()
                .any(|(cap, value)| (*value == true) != permits.iter().any(|name| name == cap))
                || permits
                    .iter()
                    .any(|name| name.as_str().is_none_or(|key| caps[key] != true))
            {
                return Err(ApiError::new(409, "PLUGIN_CAPABILITIES_CHANGED"));
            }
        }
        Ok(caps)
    }
    async fn supports(&self, cap: &str) -> Result<bool> {
        Ok(self.capabilities(false).await?[cap] == true)
    }
    async fn json(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let raw = self
            .bytes(path, params, 8 * 1024 * 1024, self.timeout)
            .await?
            .ok_or_else(invalid)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|_| invalid())?;
        if !v.is_object() {
            return Err(invalid());
        }
        Ok(v)
    }
    fn full(&self, value: &Value) -> Result<String> {
        let raw = value.as_str().ok_or_else(invalid)?;
        if raw.is_empty()
            || raw.len() > 120
            || !raw
                .bytes()
                .all(|v| v.is_ascii_alphanumeric() || b"_-".contains(&v))
        {
            return Err(invalid());
        }
        Ok(format!("{}:{raw}", self.id))
    }
    fn raw<'a>(&self, id: &'a str) -> Result<&'a str> {
        let (source, raw) = id.split_once(':').ok_or_else(invalid)?;
        if source != self.id || crate::library::reference(id).is_err() {
            return Err(invalid());
        }
        Ok(raw)
    }
    fn model(&self, kind: &str, raw: &Value) -> Result<Value> {
        let artist = kind == "artists";
        let key = if artist { "name" } else { "title" };
        let label = text(&raw[key]);
        if label.is_empty() {
            return Err(invalid());
        }
        let mut v = json!({"id":self.full(&raw["id"])?,"provider":self.id});
        v[key] = json!(label);
        let image = &raw[if artist { "imageId" } else { "coverId" }];
        if !image.is_null() && image != "" {
            v[if artist { "imageUrl" } else { "coverUrl" }] =
                json!(artwork_url(&self.full(image)?));
        }
        if artist || kind == "tracks" || kind == "albums" {
            for field in ["artistMbid", "recordingId", "releaseId"] {
                if let Some(id) = raw[field].as_str().and_then(crate::music_ref::valid_mbid) {
                    v[field] = json!(id);
                }
            }
            for field in [
                "genre", "edition", "mood", "composer", "lyricist", "producer",
            ] {
                let info = text(&raw[field]);
                if !info.is_empty() && !info.contains("://") && !info.chars().any(char::is_control)
                {
                    v[field] = json!(info);
                }
            }
            if artist && let Some(bio) = raw["bio"].as_str() {
                v["bio"] = json!(bio.trim().chars().take(1800).collect::<String>());
            }
        }
        if kind == "tracks" || kind == "albums" {
            v["artist"] = json!(text(&raw["artist"]));
            if !raw["artistId"].is_null() && raw["artistId"] != "" {
                v["artistId"] = json!(self.full(&raw["artistId"])?);
            }
            // Optional high-resolution and animated artwork from the module:
            // an absolute HTTPS URL (the module's own provider, for example the
            // Apple loops) or the core's artwork relay path. Everything else
            // arrives untouched, so a missing field stays absent.
            for field in [
                "coverUrlHi",
                "coverMotionUrl",
                "coverMotionTallUrl",
                "coverMotionPoster",
                "coverMotionTallPoster",
            ] {
                if let Some(url) = media_url(&raw[field]) {
                    v[field] = json!(url);
                }
            }
        }
        if kind == "tracks" {
            if let Some(code) = raw["isrc"].as_str().and_then(crate::music_ref::valid_isrc) {
                v["isrc"] = json!(code);
            }
            if let Some(year) = raw["year"].as_u64().filter(|v| (1000..=2999).contains(v)) {
                v["year"] = json!(year);
            }
            if let Some(bpm) = raw["bpm"].as_u64().filter(|v| (20..=400).contains(v)) {
                v["bpm"] = json!(bpm);
            }
            crate::music_ref::provider_ids(raw, &mut v);
            if !raw["albumId"].is_null() && raw["albumId"] != "" {
                v["albumId"] = json!(self.full(&raw["albumId"])?);
            }
            if let Some(value @ ("available" | "preparing" | "unavailable")) =
                raw["audioStatus"].as_str()
            {
                v["audioStatus"] = json!(value);
            }
            if raw["explicit"] == true {
                v["explicit"] = json!(true)
            }
            for (field, low, high) in [("replayGainDb", -40.0, 20.0), ("replayPeak", 0.00001, 32.0)]
            {
                if let Some(x) = raw[field].as_f64().filter(|n| (low..=high).contains(n)) {
                    v[field] = json!(x)
                }
            }
            v["album"] = json!(text(&raw["album"]));
            v["codec"] = json!(text(&raw["codec"]));
            v["duration"] = json!(
                raw["duration"]
                    .as_f64()
                    .filter(|x| *x >= 0.0)
                    .ok_or_else(invalid)?
            );
            v["artists"] = json!(self.models("artists", &raw["artists"], 10)?);
            if raw.get("bitrate").is_some() {
                v["bitrate"] = json!(
                    raw["bitrate"]
                        .as_f64()
                        .filter(|v| *v >= 0.)
                        .ok_or_else(invalid)?
                );
            }
        }
        let numbers: &[&str] = match kind {
            "tracks" => &["disc", "track", "sampleRate"],
            "albums" => &["trackCount", "year"],
            "playlists" => &["trackCount"],
            _ => &[],
        };
        for &k in numbers {
            if let Some(n) = raw.get(k) {
                v[k] = json!(n.as_u64().ok_or_else(invalid)?);
            }
        }
        Ok(v)
    }
    fn models(&self, kind: &str, raw: &Value, max: usize) -> Result<Vec<Value>> {
        if raw.is_null() {
            return Ok(vec![]);
        }
        raw.as_array()
            .filter(|v| v.len() <= max)
            .ok_or_else(invalid)?
            .iter()
            .map(|x| self.model(kind, x))
            .collect()
    }
    pub async fn discover(&self, q: Option<&str>) -> Result<Value> {
        if !self
            .supports(if q.is_some() { "search" } else { "browse" })
            .await?
        {
            return Ok(json!({}));
        }
        let raw = if let Some(q) = q {
            self.json("/catalog/search", &[("q", q)]).await?
        } else {
            self.json("/catalog/featured", &[]).await?
        };
        let mut data = json!({});
        for kind in ["tracks", "albums", "artists", "playlists"] {
            data[kind] = json!(self.models(kind, &raw[kind], 200)?);
        }
        Ok(data)
    }
    pub async fn list(&self, kind: &str, artist: Option<&str>, page: Page) -> Result<Value> {
        if !self.supports("browse").await? {
            return Ok(page.json(vec![], 0));
        }
        let route = if let Some(id) = artist {
            format!("/catalog/artists/{}/tracks", self.raw(id)?)
        } else {
            format!("/catalog/{kind}")
        };
        let raw = self
            .json(
                &route,
                &[
                    ("limit", &page.limit.to_string()),
                    ("offset", &page.offset.to_string()),
                ],
            )
            .await?;
        if !raw["items"].is_array() {
            return Err(invalid());
        }
        let items = self.models(kind, &raw["items"], page.limit as usize)?;
        let total = raw["total"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(invalid)?;
        if !items.is_empty() && page.offset.saturating_add(items.len() as i64) > total {
            return Err(invalid());
        }
        Ok(page.json(items, total))
    }
    /// A conditional sync can reuse short-lived metadata, never the tracks.
    /// Full refreshes bypass it, and an unavailable module invalidates the entry.
    pub async fn summary(&self, id: &str, conditional: bool) -> Result<Value> {
        if conditional
            && let Some((time, value)) = self.summaries.lock().await.get(id)
            && time.elapsed() < Duration::from_secs(15)
        {
            return Ok(value.clone());
        }
        let result = self.detail("playlists", id).await;
        let mut cache = self.summaries.lock().await;
        cache.remove(id);
        let mut row = result?;
        row.as_object_mut().unwrap().remove("tracks");
        if cache.len() >= 1024 {
            cache.retain(|_, (time, _)| time.elapsed() < Duration::from_secs(15));
        }
        if cache.len() < 1024 {
            cache.insert(id.to_owned(), (Instant::now(), row.clone()));
        }
        Ok(row)
    }
    pub async fn detail(&self, kind: &str, id: &str) -> Result<Value> {
        // Resolve canonical tracks even for a search-only module.
        self.capabilities(false).await?;
        let raw = self
            .json(&format!("/catalog/{kind}/{}", self.raw(id)?), &[])
            .await?;
        if kind == "artists" {
            let artist = self.model("artists", &raw["artist"])?;
            if artist["id"] != id {
                return Err(invalid());
            }
            return Ok(
                json!({"artist":artist,"albums":self.models("albums",&raw["albums"],5000)?,
                "tracks":self.models("tracks",&raw["tracks"],5000)?,"singles":[],"playlists":[],"playlistsStatus":"empty"}),
            );
        }
        let mut item = self.model(kind, &raw)?;
        if item["id"] != id {
            return Err(invalid());
        }
        if matches!(kind, "albums" | "playlists") {
            if !raw["tracks"].is_array() {
                return Err(invalid());
            }
            let tracks = self.models("tracks", &raw["tracks"], 5000)?;
            item["trackCount"] = json!(tracks.len());
            item["tracks"] = Value::Array(tracks);
        }
        Ok(item)
    }
    /// Prefijo del fichero de audio del módulo (para leer su `sidx` y generar
    /// la lista HLS en el servidor). Devuelve hasta 64 KB; el módulo puede
    /// ignorar el rango y devolver 200 con todo el fichero.
    pub async fn prefix(&self, id: &str, options: &AudioOptions) -> Result<Option<Vec<u8>>> {
        let _slot = self.permit().await?;
        let req = self
            .request(Method::GET, &format!("/audio/{}", self.raw(id)?))
            .query(&options.params())
            .header(header::RANGE, "bytes=0-65535");
        let res = req.send().await.map_err(|_| unavailable())?;
        let status = res.status();
        if !matches!(status.as_u16(), 200 | 206) {
            return Err(status_error(status));
        }
        let mut bytes = Vec::with_capacity(65536);
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk.map_err(|_| unavailable())?);
            if bytes.len() >= 65536 {
                break;
            }
        }
        Ok(Some(bytes))
    }
    pub async fn lyrics(&self, id: &str) -> Result<Option<String>> {
        if !self.supports("lyrics").await? {
            return Ok(None);
        }
        self.bytes(
            &format!("/lyrics/{}", self.raw(id)?),
            &[],
            2 * 1024 * 1024,
            self.timeout,
        )
        .await?
        .map(|v| String::from_utf8(v).map_err(|_| invalid()))
        .transpose()
    }
    /// Optional protected rendition: the module answers with ClearKey keys and
    /// a DASH manifest whose segment references are relative to the core audio
    /// route. A 404 means the module offers no protected playback and the core
    /// serves its progressive descriptor as usual.
    pub async fn playback(&self, id: &str, options: &AudioOptions) -> Result<Option<Value>> {
        let raw = self.raw(id)?;
        let mut params = options.params();
        params.push(("core", self.id.as_str()));
        let bytes = match self
            .bytes(
                &format!("/playback/{raw}"),
                &params,
                256 * 1024,
                self.timeout,
            )
            .await
        {
            Ok(bytes) => bytes,
            Err(error) if error.code == "NOT_FOUND" && error.status == 404 => return Ok(None),
            Err(error) => return Err(error),
        };
        let value: Value =
            serde_json::from_slice(&bytes.ok_or_else(invalid)?).map_err(|_| invalid())?;
        if value["drm"] != "clearkey" {
            return Err(invalid());
        }
        let keys = value["keys"].as_object().ok_or_else(invalid)?;
        if keys.is_empty() || keys.len() > 16 {
            return Err(invalid());
        }
        let hex = |value: &Value| -> Option<String> {
            let text = value.as_str()?;
            (text.len() == 32
                && text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
            .then(|| text.to_owned())
        };
        let mut map = serde_json::Map::new();
        for (kid, key) in keys {
            let value = hex(&json!(key.as_str())).ok_or_else(invalid)?;
            let kid_hex = hex(&json!(kid.as_str())).ok_or_else(invalid)?;
            map.insert(kid_hex, json!(value));
        }
        let manifest = value["manifest"].as_str().ok_or_else(invalid)?;
        if manifest.len() > 256 * 1024
            || manifest.len() < 40
            || !manifest.starts_with(['<', ' ', '\t'])
            || !manifest.as_bytes()[..400.min(manifest.len())]
                .windows(3)
                .any(|w| w == b"MPD")
        {
            return Err(invalid());
        }
        let info = &value["info"];
        Ok(Some(json!({
            "drm": "clearkey", "keys": Value::Object(map), "manifest": manifest,
            "info": {"codec": text(&info["codec"]), "bitrate": info["bitrate"].as_i64().filter(|n| *n >= 0).unwrap_or(0),
            "sampleRate": info["sampleRate"].as_i64().filter(|n| *n >= 0).unwrap_or(0)},
        })))
    }
    pub async fn stream(
        &self,
        id: &str,
        method: Method,
        headers: &HeaderMap,
        options: Option<AudioOptions>,
        extra: &[(String, String)],
    ) -> Result<Response> {
        let kind = if options.is_some() {
            "audio"
        } else {
            "artwork"
        };
        if !self.supports(kind).await? {
            return Err(ApiError::missing());
        }
        let slot = self.permit().await?;
        let mut req = self.request(method.clone(), &format!("/{kind}/{}", self.raw(id)?));
        if let Some(opts) = &options {
            // Modules own the parameter language of the audio they serve, and a
            // protected MPD addresses init and media segments on this same
            // route, so the canonical options go first and the rest follows.
            req = req.query(&opts.params());
            for (key, value) in extra {
                req = req.query(&[(key, value)]);
            }
        }
        for key in ["range", "if-range", "if-none-match", "if-modified-since"] {
            if let Some(value) = headers.get(key) {
                req = req.header(key, value);
            }
        }
        let res = req.send().await.map_err(|_| unavailable())?;
        let status = res.status();
        if !matches!(status.as_u16(), 200 | 206 | 304 | 416) {
            return Err(status_error(status));
        }
        if status.is_success() {
            let ty = res
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let valid = if options.is_some() {
                ty.starts_with("audio/") || matches!(ty.as_str(), "application/ogg" | "video/mp4")
            } else {
                matches!(
                    ty.as_str(),
                    "image/jpeg" | "image/png" | "image/avif" | "image/webp" | "image/gif"
                )
            };
            if !valid {
                return Err(invalid());
            }
        }
        let mut reply = Response::builder().status(status);
        for key in [
            "content-type",
            "content-length",
            "content-range",
            "accept-ranges",
            "etag",
            "last-modified",
            "x-audio-codec",
            "x-audio-bitrate",
            "x-audio-sample-rate",
            "x-audio-duration",
        ] {
            if let Some(value) = res.headers().get(key) {
                reply = reply.header(key, value);
            }
        }
        let body = if method == Method::HEAD || status == 304 {
            Body::empty()
        } else {
            // Holding the permit until the stream ends bounds active upstream readers too.
            Body::from_stream(res.bytes_stream().map(move |chunk| {
                let _ = &slot;
                chunk
            }))
        };
        reply.body(body).map_err(|_| invalid())
    }
}
fn text(v: &Value) -> String {
    v.as_str()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(300)
        .collect()
}

/// Media URL de arte del módulo: HTTPS absoluto (el propio proveedor del
/// módulo, p. ej. los loops de Apple) o la ruta de artwork del core. Se
/// rechaza todo lo demás; el CSP del portal decide qué hosts carga el
/// navegador.
fn media_url(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    let ok =
        (text.starts_with("https://") && text.len() <= 2048 && !text.chars().any(char::is_control))
            || (text.starts_with("/api/v1/") && text.len() <= 512 && !text.contains(".."));
    ok.then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_fields_and_missing_relationships() {
        let r = Remote::new(
            "example".into(),
            "http://127.0.0.1:42",
            "x".repeat(20),
            1000,
        )
        .unwrap();
        let t=r.model("tracks",&json!({"id":"t","title":"Test","duration":12.5,"streamUrl":"private","coverUrl":"external"})).unwrap();
        assert_eq!(t["id"], "example:t");
        for key in ["streamUrl", "coverUrl", "artistId", "albumId"] {
            assert!(t.get(key).is_none());
        }
        assert!(
            r.model(
                "tracks",
                &json!({"id":"t","title":"Test","duration":1,"track":1.5})
            )
            .is_err()
        );
    }
}
