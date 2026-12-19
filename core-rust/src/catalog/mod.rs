//! Native catalog. A local library and a remote HTTP module implement the
//! same public resource namespace. Only the latter makes network requests.
pub(crate) mod discovery;
pub(crate) mod downloads;
mod edits;
pub(crate) mod extensions;
mod folders;
mod local;
pub(crate) mod matching;
mod media;
mod registry;
mod remote;
pub use registry::Registry;
mod routes;
mod scan;
mod sidx;
mod tags;
pub(crate) mod uploads;

use crate::{
    error::{ApiError, Result},
    library,
};
use local::Local;
use media::Media;
use remote::Remote;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

type Failure = Box<dyn std::error::Error + Send + Sync>;
type Query = HashMap<String, String>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Access {
    /// None is an unrestricted local account. A restricted empty list grants nothing.
    pub sources: Option<Vec<String>>,
    #[serde(skip)]
    pub online: bool,
    pub connect: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clean_only: bool,
    pub download: bool,
    pub transcode: bool,
}
impl Default for Access {
    fn default() -> Self {
        Self {
            sources: None,
            connect: true,
            clean_only: false,
            online: false,
            download: true,
            transcode: true,
        }
    }
}
impl Access {
    pub fn permitted_track(&self, item: &Value) -> bool {
        if !self.clean_only {
            return true;
        }
        let item = if item["track"].is_object() {
            &item["track"]
        } else {
            item
        };
        let title = item["title"].as_str().unwrap_or("").to_ascii_lowercase();
        item["explicit"] != true && !title.contains("[explicit") && !title.contains("(explicit")
    }
    pub fn clean_results(&self, data: &mut Value) {
        if !self.clean_only {
            return;
        }
        match data {
            Value::Object(obj) => {
                for item in obj.values_mut() {
                    self.clean_results(item)
                }
            }
            Value::Array(values) => {
                values.retain(|v| self.permitted_track(v));
                for v in values {
                    self.clean_results(v)
                }
            }
            _ => {}
        }
    }
    pub fn allows(&self, id: &str) -> bool {
        self.sources
            .as_ref()
            .is_none_or(|sources| sources.iter().any(|s| s == id))
    }
    pub fn check(&self, id: &str) -> Result<()> {
        if self.allows(library::reference(id)?) {
            Ok(())
        } else {
            Err(ApiError::missing())
        }
    }
    pub fn filter_library(&self, data: &mut Value) {
        if self.sources.is_none() && !self.clean_only {
            return;
        }
        let allowed = |v: &Value| {
            self.permitted_track(v) && v["id"].as_str().is_some_and(|id| self.check(id).is_ok())
        };
        for key in ["savedAlbums", "savedPlaylists", "following", "items"] {
            if let Some(rows) = data.get_mut(key).and_then(Value::as_array_mut) {
                rows.retain(allowed);
            }
        }
        if let Some(rows) = data.get_mut("favorites").and_then(Value::as_array_mut) {
            rows.retain(|v| allowed(&v["track"]));
        }
        if let Some(p) = data.get_mut("playlist")
            && let Some(rows) = p.get_mut("tracks").and_then(Value::as_array_mut)
        {
            rows.retain(|v| allowed(&v["track"]));
        }
    }
}

fn artwork_url(id: &str) -> String {
    format!("/api/v1/catalog/artwork/{}", id.replace(':', "%3A"))
}
fn safe_file(root: &Path, rel: &str) -> std::io::Result<PathBuf> {
    let file = root.join(rel);
    let canonical = file.canonicalize()?;
    if canonical != file || !file.starts_with(root) || !file.is_file() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    Ok(file)
}

#[derive(Clone, Copy)]
struct Page {
    limit: i64,
    offset: i64,
}
impl Page {
    fn parse(q: &Query) -> Result<Self> {
        let read = |key, default| {
            q.get(key)
                .filter(|v| !v.is_empty())
                .map_or(default, |v| v.parse::<i64>().unwrap_or(-1))
        };
        let p = Self {
            limit: read("limit", 200),
            offset: read("offset", 0),
        };
        if !(1..=500).contains(&p.limit) || !(0..=9007199254740991).contains(&p.offset) {
            return Err(ApiError::invalid("Invalid pagination."));
        }
        Ok(p)
    }
    fn json(self, items: Vec<Value>, total: i64) -> Value {
        let mut result = json!({"total":total,"offset":self.offset,"limit":self.limit});
        result["items"] = Value::Array(items);
        result
    }
}
#[derive(Default, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Switch {
    enabled: Option<bool>,
    music_dir: Option<PathBuf>,
}
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    enabled: Option<bool>,
    music_dir: Option<PathBuf>,
    origin: Option<String>,
    token_file: Option<PathBuf>,
    timeout_ms: Option<u64>,
}
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Settings {
    version: u32,
    #[serde(default)]
    library: Switch,
    #[serde(default)]
    external: Switch,
    default_source: Option<String>,
    #[serde(default)]
    sources: Vec<Entry>,
}

#[derive(Clone)]
enum Driver {
    Local(Arc<Local>),
    Http(Arc<Remote>),
}
impl Driver {
    fn same_instance(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Http(a), Self::Http(b)) => Arc::ptr_eq(a, b),
            (Self::Local(a), Self::Local(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// One flag per active driver. Long audio responses do not retain a snapshot
/// of the catalog, and changing a display name does not interrupt playback.
#[derive(Clone)]
pub(crate) struct StreamAccess(Arc<AtomicBool>);
impl StreamAccess {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
    pub fn active(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn revoke(&self) {
        self.0.store(false, Ordering::Release);
    }
}
#[derive(Clone)]
struct Source {
    id: String,
    name: String,
    driver: Driver,
    stream_access: StreamAccess,
}
impl Source {
    fn info(&self) -> Value {
        json!({"id":self.id,"name":self.name,"type":match self.driver{Driver::Local(_)=>"local",Driver::Http(_)=>"http"}})
    }
    async fn health(&self) -> Value {
        let mut data = self.info();
        let caps = match &self.driver {
            Driver::Local(local) => {
                let status = local.status();
                if status["lastScan"].is_null() && !status["error"].is_null() {
                    Err(ApiError::new(503, "SOURCE_UNAVAILABLE"))
                } else {
                    Ok(
                        json!({"browse":true,"search":true,"audio":true,"artwork":true,"lyrics":true,"download":true}),
                    )
                }
            }
            Driver::Http(r) => r.capabilities(true).await,
        };
        data["available"] = json!(caps.is_ok());
        match caps {
            Ok(c) => data["capabilities"] = c,
            Err(_) => data["error"] = json!("SOURCE_UNAVAILABLE"),
        }
        data
    }
    async fn detail(&self, kind: &str, id: &str) -> Result<Value> {
        match &self.driver {
            Driver::Local(s) => s.detail(kind, id).await,
            Driver::Http(r) => r.detail(kind, id).await,
        }
    }
    async fn discover(&self, q: Option<&str>, following: &[String]) -> Result<Value> {
        match &self.driver {
            Driver::Local(s) => {
                if let Some(q) = q {
                    s.search(q).await
                } else {
                    s.featured(following.to_vec()).await
                }
            }
            Driver::Http(r) => r.discover(q).await,
        }
    }
}

pub struct Catalog {
    revision: String,
    sources: Vec<Source>,
    default: Option<String>,
    external: bool,
    media: Arc<Media>,
}

pub use duomusic_protocol::valid_source;
impl Catalog {
    pub fn ids(&self) -> Vec<String> {
        self.sources.iter().map(|s| s.id.clone()).collect()
    }
    fn default_for(&self, access: &Access) -> Option<&str> {
        self.default
            .as_deref()
            .filter(|id| access.allows(id))
            .or_else(|| {
                self.sources
                    .iter()
                    .find(|s| access.allows(&s.id))
                    .map(|s| s.id.as_str())
            })
    }
    fn source(&self, id: &str, access: &Access) -> Result<&Source> {
        self.sources
            .iter()
            .find(|source| source.id == id && access.allows(id))
            .ok_or_else(|| ApiError::new(404, "SOURCE_NOT_FOUND"))
    }
    fn resource(&self, id: &str, access: &Access) -> Result<&Source> {
        self.source(library::reference(id)?, access)
    }
    pub async fn detail(&self, kind: &str, id: &str, access: &Access) -> Result<Value> {
        let mut item = self.resource(id, access)?.detail(kind, id).await?;
        if kind == "tracks" && !access.permitted_track(&item) {
            return Err(ApiError::missing());
        }
        access.clean_results(&mut item);
        Ok(item)
    }
    /// Fetch local references in one query per source. Do not fetch a playlist's
    /// individual tracks just to refresh its saved title, artwork and count.
    pub async fn resolve(
        &self,
        kind: &'static str,
        ids: &[&str],
        access: &Access,
        conditional: bool,
    ) -> Result<HashMap<String, Value>> {
        let tracks = kind == "tracks";
        let mut local = HashMap::<&str, Vec<String>>::new();
        let mut remote = Vec::new();
        let mut out = HashMap::with_capacity(ids.len());
        for &id in ids {
            let source = match self.resource(id, access) {
                Ok(source) => source,
                Err(_) if !tracks => continue,
                Err(e) => return Err(e),
            };
            match &source.driver {
                Driver::Local(_) => local.entry(&source.id).or_default().push(id.to_owned()),
                Driver::Http(r) => remote.push((r, id)),
            }
        }
        for (key, values) in local {
            let Driver::Local(driver) = &self.source(key, access)?.driver else {
                unreachable!()
            };
            let rows = match driver.records(kind, values).await {
                Ok(v) => v,
                Err(_) if !tracks => continue,
                Err(e) => return Err(e),
            };
            for v in rows {
                out.insert(
                    v["id"].as_str().ok_or_else(ApiError::missing)?.to_owned(),
                    v,
                );
            }
        }
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(if tracks { 60 } else { 12 });
        for batch in remote.chunks(8) {
            let jobs = batch.iter().map(|(r, id)| async move {
                let result = if tracks {
                    r.detail("tracks", id).await
                } else {
                    r.summary(id, conditional).await
                };
                (*id, result)
            });
            let Ok(results) =
                tokio::time::timeout_at(deadline, futures_util::future::join_all(jobs)).await
            else {
                if tracks {
                    return Err(ApiError::new(503, "SOURCE_UNAVAILABLE"));
                }
                break;
            };
            for (id, result) in results {
                match result {
                    Ok(v) => {
                        out.insert(id.to_owned(), v);
                    }
                    Err(e) if tracks => return Err(e),
                    Err(_) => {}
                }
            }
        }
        if tracks && access.clean_only {
            out.retain(|_, t| access.permitted_track(t))
        }
        Ok(out)
    }
    fn configuration(&self, access: &Access) -> Value {
        let local = self
            .sources
            .iter()
            .any(|s| access.allows(&s.id) && matches!(s.driver, Driver::Local(_)));
        json!({"library":{"enabled":local},"external":{"enabled":self.external}})
    }
    pub fn info(&self, public_url: &str, private: bool) -> Value {
        let info: Vec<_> = self
            .sources
            .iter()
            .filter(|_| !private)
            .map(Source::info)
            .collect();
        let settings = self.configuration(&Access::default());
        let local = settings["library"]["enabled"] == true;
        json!({
            "name":"DuoMusic","apiVersion":1,"version":env!("CARGO_PKG_VERSION"),"runtime":{"core":"rust","catalog":"rust"},
            "sources":info,"providers":if private{vec![]}else{self.ids()},"defaultSource":if private{None}else{self.default.as_deref()},
            "configuration":settings,"authentication":["cookie","bearer"],
            "limits":{"favorites":5000,"playlists":200,"savedAlbums":200,"savedPlaylists":200,"playlistTracks":5000,"following":1000},
            "capabilities":{"modularSources":true,"moduleApiVersion":1,"catalogMatching":true,"discovery":true,"collections":true,"musicRequests":true,"moduleExtensions":true,"localFiles":local,"serverSideAudio":true,"downloads":true,"prepareNext":true,
                "byteRanges":true,"connect":true,"connectRoles":["player","controller","both"],"connectPlatforms":["ios","android","web","desktop"],"connectIdle":true,"lyrics":true,"audioFormats":["original","mp4","mp3"],
                "playbackProfiles":["progressive","fmp4-indexed"],"libraryPaging":true,
                "privateArtwork":private,"history":false,"personalization":false,"spotifyImports":false,"pairing":false},
            "documentation":{"client":format!("{public_url}/api/v1/openapi.json"),"modules":format!("{public_url}/api/v1/modules/openapi.json")}
        })
    }
    pub(crate) fn monitored_folders(&self) -> Vec<(String, std::path::PathBuf)> {
        self.sources
            .iter()
            .filter_map(|s| match &s.driver {
                Driver::Local(local) if !local.relocating() => Some((s.id.clone(), local.root())),
                _ => None,
            })
            .collect()
    }
    pub fn module_health(&self) -> Value {
        Value::Array(
            self.sources
                .iter()
                .filter_map(|s| {
                    let Driver::Http(remote) = &s.driver else {
                        return None;
                    };
                    let mut row = remote.health()?;
                    row["id"] = json!(s.id);
                    row["name"] = json!(s.name);
                    Some(row)
                })
                .collect(),
        )
    }
    pub fn status(&self, start: bool, confirm: bool) -> Value {
        self.scan_status(start, confirm, None, None)
    }
    pub fn scan_status(
        &self,
        start: bool,
        confirm: bool,
        only: Option<&str>,
        review: Option<&str>,
    ) -> Value {
        let mut all = json!({});
        let mut any = false;
        let mut first = None;
        for source in &self.sources {
            if let Driver::Local(local) = &source.driver
                && only.is_none_or(|id| source.id == id)
            {
                if start {
                    local.review_scan(confirm, review.map(String::from));
                }
                let data = local.status();
                any |= data["scanning"] == true;
                if first.is_none() || local.id == "local" {
                    first = Some(data.clone());
                }
                all[&local.id] = data;
            }
        }
        let mut status = first.unwrap_or_else(|| json!({"lastScan":null,"error":null}));
        status["scanning"] = json!(any);
        status["libraries"] = all;
        status
    }
}
