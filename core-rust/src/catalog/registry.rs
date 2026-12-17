//! Live inventory. A writer prepares an immutable snapshot, verifies any new
//! HTTP credentials and commits the overrides before publishing it. No reader
//! waits for add-on I/O. The operator's file is never edited by the web UI.
mod relocation;
mod repositories;
use super::{
    Catalog, Driver, Entry, Failure, Local, Media, Remote, Settings, Source, valid_source,
};
use crate::{
    auth::digest,
    db::{self, Store, one, transaction},
    error::{ApiError, Result},
};
use axum::http::Method;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Preferences {
    default_source: Option<String>,
    overrides: BTreeMap<String, Override>,
    // IDs remain bound to one origin, even after removal. Otherwise old
    // account grants and favorites could be silently assigned to another site.
    bindings: BTreeMap<String, String>,
    modules: BTreeMap<String, Module>,
    folders: BTreeMap<String, PathBuf>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Override {
    name: Option<String>,
    enabled: Option<bool>,
    timeout_ms: Option<u64>,
    fingerprint: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Module {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    package: Option<Value>,
    origin: String,
    token: String,
}

struct Policy {
    changed: tokio::sync::watch::Sender<()>,
    folders: super::folders::Folders,
    data: PathBuf,
    file: Option<PathBuf>,
    origins: Vec<String>,
    interval: u64,
    slots: Arc<Semaphore>,
    media: Arc<Media>,
}
struct Item {
    config: Entry,
    source: Option<Source>,
    signature: String,
    managed: bool,
    blocked: bool,
    fingerprint: String,
}
struct State {
    revision: String,
    catalog: Arc<Catalog>,
    items: Vec<Item>,
    prefs: Preferences,
    file: Settings,
}
pub struct Registry {
    policy: Policy,
    pub(crate) uploads: super::uploads::Uploads,
    store: Store,
    writer: Mutex<()>,
    active: RwLock<Arc<State>>,
    changed: tokio::sync::watch::Sender<()>,
}

fn normalized_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then(|| url.origin().ascii_serialization())
}
fn invalid() -> ApiError {
    ApiError::invalid("Invalid source settings.")
}
fn blocked() -> ApiError {
    ApiError::new(403, "SOURCE_POLICY")
}
fn conflict() -> ApiError {
    ApiError::new(409, "SOURCE_REVISION_CHANGED")
}

impl Policy {
    fn open(data: &Path) -> std::result::Result<Self, Failure> {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(data)?;
        let data = data.canonicalize()?;
        let file = env::var_os("SOURCES_FILE")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let mut origins = vec![];
        for raw in env::var("ADDON_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let origin = normalized_origin(raw).ok_or("Invalid ADDON_ORIGINS")?;
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        if origins.len() > 32 {
            return Err("Too many approved add-on origins".into());
        }
        let interval = env::var("SCAN_INTERVAL_SECONDS")
            .unwrap_or_else(|_| "300".into())
            .parse()?;
        if interval > 2147483 {
            return Err("Invalid SCAN_INTERVAL_SECONDS".into());
        }
        let media = Arc::new(Media::new(&data)?);
        Ok(Self {
            changed: tokio::sync::watch::channel(()).0,
            folders: super::folders::Folders::from_env(&data)?,
            data,
            file,
            origins,
            interval,
            slots: Arc::new(Semaphore::new(2)),
            media,
        })
    }

    fn file(&self) -> std::result::Result<Settings, Failure> {
        let raw: Value = if let Some(path) = &self.file {
            serde_json::from_slice(&fs::read(path)?)?
        } else {
            json!({"version":1})
        };
        if raw.get("modules").is_some() {
            return Err("Use external.enabled to configure HTTP modules.".into());
        }
        let mut file: Settings = serde_json::from_value(raw)?;
        if file.version != 1 || file.sources.len() > 16 {
            return Err("Invalid source configuration".into());
        }
        if !file.sources.iter().any(|e| e.id == "local") {
            file.sources.insert(
                0,
                serde_json::from_value(json!({"id":"local","type":"local"}))?,
            );
        }
        Ok(file)
    }

    fn secret(&self, entry: &Entry) -> std::result::Result<String, Failure> {
        let file = entry
            .token_file
            .as_ref()
            .ok_or("HTTP modules require tokenFile")?;
        let path = self
            .file
            .as_ref()
            .and_then(|p| p.parent())
            .unwrap_or(Path::new("."))
            .join(file);
        let stat = fs::metadata(&path)?;
        if !stat.is_file() || stat.len() > 1024 {
            return Err("Invalid token file".into());
        }
        Ok(fs::read_to_string(path)?.trim().to_owned())
    }

    fn load(
        &self,
        file: Settings,
        prefs: Preferences,
        previous: Option<&State>,
        reread_secrets: bool,
    ) -> std::result::Result<State, Failure> {
        let external = file.external.enabled.unwrap_or(!self.origins.is_empty());
        let local_enabled = file.library.enabled.unwrap_or(true);
        let mut definitions = file.sources.clone();
        for (id, m) in &prefs.modules {
            definitions.push(serde_json::from_value(
                json!({"type":"http","origin":m.origin,"id":id}),
            )?);
        }
        for (id, music_dir) in &prefs.folders {
            definitions.push(serde_json::from_value(
                json!({"type":"local","id":id,"musicDir":music_dir}),
            )?);
        }
        let mut known = HashSet::new();
        let mut sources = vec![];
        let mut items = vec![];
        for (pos, mut e) in definitions.into_iter().enumerate() {
            if !valid_source(&e.id)
                || !known.insert(e.id.clone())
                || !matches!(e.kind.as_str(), "local" | "http")
                || e.id == "local" && e.kind != "local"
            {
                return Err("Invalid or duplicate source ID or type".into());
            }
            let managed = pos >= file.sources.len();
            let local = e.kind == "local";
            let origin = e.origin.as_deref().and_then(normalized_origin);
            let blocked = if local {
                !local_enabled
                    || (managed
                        && !e.music_dir.as_ref().is_some_and(|p| {
                            self.folders.allowed(p)
                                || (self.folders.in_scope(p)
                                    && std::fs::symlink_metadata(p)
                                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                                    && Local::verified_root(&e.id, &self.data)
                                        .is_some_and(|saved| self.folders.allowed(&saved)))
                        }))
            } else {
                !external
                    || (managed
                        && !origin
                            .as_ref()
                            .is_some_and(|url| self.origins.contains(url)))
            };
            if local && e.id == "local" {
                e.music_dir = Some(
                    file.library
                        .music_dir
                        .clone()
                        .or(e.music_dir)
                        .unwrap_or_else(|| {
                            env::var_os("MUSIC_DIR")
                                .unwrap_or_else(|| "./music".into())
                                .into()
                        }),
                );
            }
            let fingerprint =
                digest(&json!([e.kind, origin, e.music_dir, e.token_file, managed]).to_string());
            if let Some(changes) = prefs
                .overrides
                .get(&e.id)
                .filter(|o| o.fingerprint == fingerprint)
            {
                if let Some(name) = &changes.name {
                    e.name = Some(name.clone());
                }
                if let Some(enabled) = changes.enabled {
                    e.enabled = Some(enabled);
                }
                if let Some(value) = changes.timeout_ms {
                    e.timeout_ms = Some(value);
                }
            }
            let name = e.name.clone().unwrap_or_else(|| {
                if e.id == "local" {
                    "Biblioteca local".into()
                } else {
                    e.id.clone()
                }
            });
            e.name = Some(name.clone());
            let mut signature = String::new();
            let source = if e.enabled == Some(false) || blocked {
                None
            } else {
                let old = previous.and_then(|s| s.items.iter().find(|i| i.config.id == e.id));
                let driver = if local {
                    let root = e
                        .music_dir
                        .as_ref()
                        .ok_or("Additional local libraries require musicDir")?;
                    let resolved = root.canonicalize().or_else(|_| std::path::absolute(root))?;
                    if managed && &resolved != root {
                        return Err("Folder is no longer authorized".into());
                    }
                    let cached =
                        old.and_then(|i| i.source.as_ref())
                            .and_then(|s| match &s.driver {
                                Driver::Local(l) if l.configured == resolved => Some(l.clone()),
                                _ => None,
                            });
                    let library = match cached {
                        Some(cached) => cached,
                        None => Local::open(
                            &e.id,
                            root,
                            &self.data,
                            &self.folders,
                            self.slots.clone(),
                            self.changed.clone(),
                        )?,
                    };
                    if managed && &library.configured != root {
                        return Err("Folder changed during activation".into());
                    }
                    if sources.iter().any(|s:&Source|matches!(&s.driver,Driver::Local(other)
                        if library.root().starts_with(other.root())||other.root().starts_with(library.root()))){
                        return Err("Local library roots must not overlap".into());
                    }
                    Driver::Local(library)
                } else if !managed
                    && !reread_secrets
                    && let Some(previous) = old
                    && previous.config.timeout_ms == e.timeout_ms
                    && previous.fingerprint == fingerprint
                    && let Some(source) = &previous.source
                {
                    signature = previous.signature.clone();
                    source.driver.clone()
                } else {
                    let origin = origin.as_deref().ok_or("Invalid HTTP module origin")?;
                    let token = if managed {
                        prefs.modules[&e.id].token.clone()
                    } else {
                        self.secret(&e)?
                    };
                    let timeout = e.timeout_ms.unwrap_or(15000);
                    let approved = prefs
                        .modules
                        .get(&e.id)
                        .and_then(|m| m.package.as_ref())
                        .and_then(|v| v.get("permissions"));
                    signature = digest(&json!([origin, timeout, token, approved]).to_string());
                    let cached = old
                        .filter(|i| i.signature == signature)
                        .and_then(|i| i.source.as_ref());
                    if let Some(s) = cached {
                        s.driver.clone()
                    } else {
                        Driver::Http(Arc::new(
                            Remote::new(e.id.clone(), origin, token, timeout)?
                                .permissions(approved)
                                .notify(self.changed.clone()),
                        ))
                    }
                };
                let source = Source {
                    id: e.id.clone(),
                    name,
                    stream_access: old
                        .and_then(|item| item.source.as_ref())
                        .filter(|s| s.driver.same_instance(&driver))
                        .map(|s| s.stream_access.clone())
                        .unwrap_or_else(super::StreamAccess::new),
                    driver,
                };
                sources.push(source.clone());
                Some(source)
            };
            items.push(Item {
                config: e,
                managed,
                blocked,
                source,
                signature,
                fingerprint,
            });
        }
        if sources.len() > 16
            || items.len() > 32
            || file
                .default_source
                .as_ref()
                .is_some_and(|id| !known.contains(id))
        {
            return Err("Too many active sources or invalid defaultSource".into());
        }
        let default = prefs
            .default_source
            .as_ref()
            .or(file.default_source.as_ref())
            .filter(|id| sources.iter().any(|s| s.id == **id))
            .cloned()
            .or_else(|| {
                sources
                    .iter()
                    .find(|s| s.id == "local")
                    .or(sources.first())
                    .map(|s| s.id.clone())
            });
        let revision = uuid::Uuid::new_v4().to_string();
        let catalog = Arc::new(Catalog {
            revision: revision.clone(),
            sources,
            default,
            external,
            media: self.media.clone(),
        });
        Ok(State {
            revision,
            catalog,
            items,
            prefs,
            file,
        })
    }

    fn start(&self, state: &State, previous: Option<&State>) {
        for source in &state.catalog.sources {
            let Driver::Local(library) = &source.driver else {
                continue;
            };
            if previous.is_some_and(|s| {
                s.catalog
                    .sources
                    .iter()
                    .any(|old| matches!(&old.driver,Driver::Local(l) if Arc::ptr_eq(l,library)))
            }) {
                continue;
            }
            library.scan(false);
            if self.interval > 0 {
                let interval = self.interval;
                let weak = Arc::downgrade(library);
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(interval)).await;
                        let Some(local) = weak.upgrade() else { break };
                        local.scan(false);
                    }
                });
            }
        }
    }
}

impl State {
    fn item(&self, id: &str) -> Result<&Item> {
        self.items
            .iter()
            .find(|s| s.config.id == id)
            .ok_or_else(ApiError::missing)
    }
    fn inventory(&self, policy: &Policy) -> Value {
        let items=self.items.iter().map(|item|{
            let e=&item.config;
            let mut info=json!({"id":e.id,"name":e.name,"type":e.kind,"enabled":item.source.is_some(),
               "managed":item.managed,"blocked":item.blocked,"isDefault":self.catalog.default.as_ref()==Some(&e.id)});
            if e.kind=="http"{
                info["origin"]=json!(e.origin.as_deref().and_then(normalized_origin));
                info["timeoutMs"]=json!(e.timeout_ms.unwrap_or(15000));
                if let Some(module)=self.prefs.modules.get(&e.id){info["package"]=json!(module.package)}
            }else{
                info["musicDir"]=json!(e.music_dir);
                if let Some(Source{driver:Driver::Local(l),..})=&item.source{
                    info["scan"]=l.status();
                    info["musicDir"]=json!(l.root());
                    info["canRelocate"]=json!(true);
                    info["relocated"]=json!(l.root()!=l.configured);
                    if !l.relocating() && let Some(path)=policy.folders.upload_path(&l.root()){
                        info["uploadDir"]=json!(path);
                        info["canUpload"]=json!(true);
                    }
                }
            }
            info
        }).collect::<Vec<_>>();
        json!({"revision":self.revision,"defaultSource":self.catalog.default,"items":items,
            "externalEnabled":self.catalog.external,"libraryEnabled":self.file.library.enabled.unwrap_or(true),
            "approvedOrigins":policy.origins,"fileConfigured":policy.file.is_some(),"scanInterval":policy.interval,
            "folderBase":policy.folders.base(),
            "canCreateFolders":policy.folders.can_create()&&self.file.library.enabled.unwrap_or(true),
            "maxUploadBytes":super::uploads::MAX_FILE_SIZE,
            "canAddFolders":policy.folders.configured()&&self.file.library.enabled.unwrap_or(true),"maxSources":16})
    }
}

fn given_name(b: &Value) -> Result<Option<String>> {
    b.get("name")
        .map(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|name| {
                    !name.is_empty()
                        && name.chars().count() <= 80
                        && !name.chars().any(char::is_control)
                })
                .map(String::from)
                .ok_or_else(invalid)
        })
        .transpose()
}
fn timeout(b: &Value) -> Result<Option<u64>> {
    b.get("timeoutMs")
        .map(|v| {
            v.as_u64()
                .filter(|n| (250..=15000).contains(n))
                .ok_or_else(invalid)
        })
        .transpose()
}

impl Registry {
    pub async fn open(data: &Path, store: Store) -> std::result::Result<Arc<Self>, Failure> {
        let prefs = store
            .call(|c| {
                let row = one(c, "SELECT body FROM source_settings WHERE singleton=1", [])?;
                match row {
                    Some(row) => serde_json::from_str(row["body"].as_str().ok_or_else(invalid)?)
                        .map_err(|_| invalid()),
                    None => Ok(Preferences::default()),
                }
            })
            .await
            .map_err(|_| "Invalid saved source configuration")?;
        let policy = Policy::open(data)?;
        let state = policy.load(policy.file()?, prefs, None, true)?;
        policy.start(&state, None);
        Ok(Arc::new(Self {
            changed: policy.changed.clone(),
            uploads: super::uploads::Uploads::new(),
            policy,
            store,
            writer: Mutex::new(()),
            active: RwLock::new(Arc::new(state)),
        }))
    }
    pub fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }
    /// One low-frequency observer per server, regardless of tab count.
    /// Skip disabled sources and sources without any interested listener.
    pub fn watch_modules(self: &Arc<Self>, connect: crate::connect::Connect) {
        let registry = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(manager) = registry.upgrade() else {
                    break;
                };
                let mut pending = Vec::new();
                for source in &manager.live().sources {
                    if let Driver::Http(module) = &source.driver
                        && connect.observes(&source.id).await
                    {
                        pending.push(module.clone());
                    }
                }
                drop(manager);
                for batch in pending.chunks(4) {
                    futures_util::future::join_all(batch.iter().map(|m| m.capabilities(false)))
                        .await;
                }
            }
        });
    }
    fn snapshot(&self) -> Arc<State> {
        self.active.read().unwrap().clone()
    }
    pub fn live(&self) -> Arc<Catalog> {
        self.snapshot().catalog.clone()
    }
    pub fn inventory(&self) -> Value {
        self.snapshot().inventory(&self.policy)
    }
    pub(super) fn upload_target(&self, id: &str) -> Result<Arc<Local>> {
        let state = self.snapshot();
        let item = state.item(id)?;
        match item.source.as_ref().map(|s| &s.driver) {
            Some(Driver::Local(l)) if self.policy.folders.upload_path(&l.root()).is_some() => {
                if l.relocating() {
                    return Err(ApiError::new(409, "LIBRARY_RELOCATING"));
                }
                Ok(l.clone())
            }
            _ => Err(ApiError::new(403, "UPLOAD_DISABLED")),
        }
    }
    pub(super) fn upload_directory(
        &self,
        local: &Local,
        create: bool,
    ) -> Result<rustix::fd::OwnedFd> {
        self.policy.folders.uploads(&local.root(), create)
    }
    async fn manager_valid(&self, session: String) -> Result<()> {
        let active = self
            .store
            .call(move |c| {
                Ok(one(
                    c,
                    "SELECT 1 FROM sessions s JOIN users u ON u.id=s.user_id
                LEFT JOIN linked_sessions l ON l.digest=s.digest
                LEFT JOIN local_grants g ON l.grant_id=g.id
                LEFT JOIN instance_link i ON i.singleton=1
                WHERE s.digest=?1 AND s.expires_at>?2 AND u.role='admin'
                AND (l.digest IS NULL OR (l.expires_at>?2 AND g.role='owner'
                    AND g.state='active' AND i.state='active' AND i.owner=u.id))",
                    params![session, db::now()],
                )?
                .is_some())
            })
            .await?;
        if !active {
            return Err(ApiError::unauthenticated());
        }
        Ok(())
    }
    pub(super) async fn publish_upload(&self, upload: super::uploads::Pending) -> Result<Value> {
        let _lock = self.writer.lock().await;
        let target = self.upload_target(&upload.library.id)?;
        if !Arc::ptr_eq(&target, &upload.library) {
            return Err(conflict());
        }
        // Audio validation can take several seconds. The session that was
        // authorized for the last block may have expired or been revoked.
        let session = upload.session.clone();
        self.manager_valid(session).await?;
        let directory = self.upload_directory(&target, false)?;
        let result = upload.publish(&directory)?;
        target.scan_after_upload();
        Ok(result)
    }
    async fn choices(self: &Arc<Self>, state: Arc<State>) -> Result<Vec<(String, PathBuf)>> {
        if state.file.library.enabled == Some(false) {
            return Err(blocked());
        }
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut roots = state
                .items
                .iter()
                .filter(|item| item.config.kind == "local")
                .filter_map(|item| item.config.music_dir.as_ref())
                .filter_map(|p| p.canonicalize().ok())
                .collect::<Vec<_>>();
            roots.extend(
                state
                    .catalog
                    .sources
                    .iter()
                    .filter_map(|s| match &s.driver {
                        Driver::Local(l) => Some(l.root()),
                        _ => None,
                    }),
            );
            roots.extend(
                state
                    .items
                    .iter()
                    .filter(|item| item.config.kind == "local" && item.source.is_none())
                    .filter_map(|item| Local::verified_root(&item.config.id, &manager.policy.data)),
            );
            manager.policy.folders.choices(&roots)
        })
        .await
        .map_err(|_| invalid())?
    }

    pub async fn folders(self: &Arc<Self>) -> Result<Value> {
        let choices = self.choices(self.snapshot()).await?;
        let items = choices
            .iter()
            .map(|(key, path)| json!({"key":key,"name":path.file_name().and_then(|s|s.to_str())}))
            .collect::<Vec<_>>();
        Ok(json!({"items":items}))
    }

    pub fn stats(&self) -> Value {
        self.policy.media.stats()
    }
    pub async fn clear_cache(&self) -> Result<Value> {
        self.policy.media.clear().await
    }

    fn incoming(&self, b: &Value, active: &State) -> Result<(String, String)> {
        let url = b["origin"]
            .as_str()
            .and_then(normalized_origin)
            .ok_or_else(invalid)?;
        if !active.catalog.external || !self.policy.origins.contains(&url) {
            return Err(blocked());
        }
        let token = b["token"].as_str().ok_or_else(invalid)?.trim().to_owned();
        Ok((url, token))
    }

    pub async fn probe(self: &Arc<Self>, b: &Value) -> Result<Value> {
        let active = self.snapshot();
        let start = Instant::now();
        let remote = if let Some(id) = b.get("id") {
            let id = id.as_str().ok_or_else(invalid)?;
            let item = active.item(id)?;
            if item.blocked {
                return Err(blocked());
            }
            if item.config.kind != "http" {
                return Err(invalid());
            }
            if let Some(Source {
                driver: Driver::Http(r),
                ..
            }) = &item.source
                && b.get("token").is_none()
            {
                return probe_reply(r, start).await;
            }
            let e = &item.config;
            let token = if item.managed {
                b.get("token")
                    .map(|v| v.as_str().map(String::from).ok_or_else(invalid))
                    .transpose()?
                    .unwrap_or_else(|| active.prefs.modules[id].token.clone())
            } else {
                if b.get("token").is_some() {
                    return Err(blocked());
                }
                let manager = self.clone();
                let config = e.clone();
                tokio::task::spawn_blocking(move || manager.policy.secret(&config))
                    .await
                    .map_err(|_| invalid())?
                    .map_err(|_| ApiError::new(409, "MODULE_SECRET_UNAVAILABLE"))?
            };
            Remote::new(
                id.into(),
                e.origin.as_deref().ok_or_else(invalid)?,
                token,
                e.timeout_ms.unwrap_or(15000),
            )
        } else {
            let (origin, token) = self.incoming(b, &active)?;
            Remote::new("probe".into(), &origin, token, timeout(b)?.unwrap_or(15000))
        }
        .map_err(|_| invalid())?;
        probe_reply(&remote, start).await
    }

    /// Keep publication coupled to the SQLite commit even when the browser
    /// leaves the page part way through a save.
    pub async fn change(
        self: &Arc<Self>,
        actor: String,
        method: Method,
        id: Option<String>,
        b: Value,
    ) -> Result<Value> {
        let manager = self.clone();
        tokio::spawn(async move { manager.apply(actor, method, id, b, None).await })
            .await
            .map_err(|_| ApiError::new(500, "INTERNAL_ERROR"))?
    }

    async fn apply(
        self: Arc<Self>,
        actor: String,
        method: Method,
        id: Option<String>,
        b: Value,
        package: Option<Value>,
    ) -> Result<Value> {
        let _lock = self
            .writer
            .try_lock()
            .map_err(|_| ApiError::new(409, "SOURCE_BUSY"))?;
        let old = self.snapshot();
        if b["revision"] != old.revision {
            return Err(conflict());
        }
        if old.catalog.sources.iter().any(|s| {
            matches!(&s.driver,Driver::Local(l) if l.relocating())
                && (id.is_none() && method == Method::PUT || id.as_deref() == Some(&s.id))
        }) {
            return Err(ApiError::new(409, "LIBRARY_RELOCATING"));
        }
        let mut prefs = old.prefs.clone();
        let mut reload = false;
        let mut target = String::new();
        let action = match (method, id) {
            (Method::POST, None) => {
                let create = b
                    .get("createFolder")
                    .map(|v| v.as_bool().ok_or_else(invalid))
                    .transpose()?
                    .unwrap_or(false);
                let creating = if create {
                    if b["type"] != "local"
                        || b.get("folder").is_some()
                        || old.file.library.enabled == Some(false)
                    {
                        return Err(blocked());
                    }
                    let name = given_name(&b)?.ok_or_else(invalid)?;
                    Some((name.clone(), self.policy.folders.planned(&name)?))
                } else {
                    None
                };
                let folder_key = creating
                    .as_ref()
                    .map(|(_, path)| digest(&format!("local\0{}", path.display())));
                // Folder identity must survive a display-name edit and must never
                // transfer a removed library's old grants to a different folder.
                let generated = if b["type"] == "local" && b.get("id").is_none() {
                    let key = folder_key
                        .as_deref()
                        .or_else(|| b["folder"].as_str())
                        .ok_or_else(invalid)?;
                    Some(format!("lib-{}", &digest(key)[..16]))
                } else {
                    None
                };
                let id = b["id"]
                    .as_str()
                    .or(generated.as_deref())
                    .filter(|s| valid_source(s) && *s != "local")
                    .ok_or_else(invalid)?;
                if old.item(id).is_ok() {
                    return Err(ApiError::new(409, "SOURCE_EXISTS"));
                }
                if old.catalog.sources.len() >= 16
                    || (prefs.bindings.len() >= 256 && !prefs.bindings.contains_key(id))
                {
                    return Err(ApiError::limit());
                }
                let name = given_name(&b)?.unwrap_or_else(|| id.to_owned());
                if b.get("default").is_some_and(|v| v != true) {
                    return Err(invalid());
                }
                let (binding, fingerprint, timeout_ms, event) =
                    match b.get("type").and_then(Value::as_str).unwrap_or("http") {
                        "local" => {
                            if b.get("token").is_some()
                                || b.get("musicDir").is_some()
                                || b.get("origin").is_some()
                            {
                                return Err(blocked());
                            }
                            let choice = folder_key
                                .as_deref()
                                .or_else(|| b["folder"].as_str())
                                .ok_or_else(invalid)?;
                            let path = if let Some((folder, path)) = creating {
                                if prefs.bindings.get(id).is_some_and(|v| v != choice) {
                                    return Err(ApiError::new(409, "SOURCE_ID_RESERVED"));
                                }
                                if old.items.iter().any(|entry| {
                                    entry.config.music_dir.as_ref().is_some_and(|root| {
                                        root.starts_with(&path) || path.starts_with(root)
                                    })
                                }) {
                                    return Err(ApiError::new(409, "FOLDER_IN_USE"));
                                }
                                let registry = self.clone();
                                tokio::task::spawn_blocking(move || {
                                    registry.policy.folders.create(&folder)
                                })
                                .await
                                .map_err(|_| invalid())??;
                                path
                            } else {
                                self.choices(old.clone())
                                    .await?
                                    .into_iter()
                                    .find(|(key, _)| key == choice)
                                    .map(|(_, path)| path)
                                    .ok_or_else(|| ApiError::new(409, "FOLDER_UNAVAILABLE"))?
                            };
                            let fingerprint =
                                digest(&json!(["local", null, path, null, true]).to_string());
                            prefs.folders.insert(id.into(), path);
                            (choice.to_owned(), fingerprint, None, "folder_add")
                        }
                        "http" => {
                            let (origin, token) = self.incoming(&b, &old)?;
                            let fingerprint =
                                digest(&json!(["http", origin, null, null, true]).to_string());
                            let binding = digest(&origin);
                            prefs.modules.insert(
                                id.into(),
                                Module {
                                    origin,
                                    token,
                                    package: None,
                                },
                            );
                            (binding, fingerprint, timeout(&b)?, "add")
                        }
                        _ => return Err(invalid()),
                    };
                if prefs.bindings.get(id).is_some_and(|v| v != &binding) {
                    return Err(ApiError::new(409, "SOURCE_ID_RESERVED"));
                }
                prefs.overrides.insert(
                    id.into(),
                    Override {
                        name: Some(name),
                        enabled: Some(true),
                        timeout_ms,
                        fingerprint,
                    },
                );
                prefs.bindings.insert(id.into(), binding);
                target = id.into();
                event
            }
            (Method::POST, Some(id)) if id == "reload" => {
                reload = true;
                "reload"
            }
            (Method::DELETE, Some(id)) => {
                let item = old.item(&id)?;
                if !item.managed {
                    return Err(blocked());
                }
                prefs.modules.remove(&id);
                prefs.folders.remove(&id);
                prefs.overrides.remove(&id);
                if prefs.default_source.as_ref() == Some(&id) {
                    prefs.default_source = None
                }
                target = id;
                "remove"
            }
            (Method::PATCH, Some(id)) => {
                let item = old.item(&id)?;
                if item.blocked {
                    return Err(blocked());
                }
                let change = prefs.overrides.entry(id.clone()).or_default();
                if change.fingerprint != item.fingerprint {
                    *change = Override {
                        fingerprint: item.fingerprint.clone(),
                        ..Override::default()
                    };
                }
                if let Some(name) = given_name(&b)? {
                    change.name = Some(name)
                }
                if let Some(timeout) = timeout(&b)? {
                    if item.config.kind != "http" {
                        return Err(invalid());
                    }
                    change.timeout_ms = Some(timeout);
                }
                if b.get("origin").is_some()
                    || b.get("tokenFile").is_some()
                    || b.get("musicDir").is_some()
                {
                    return Err(blocked());
                }
                if let Some(token) = b.get("token") {
                    if !item.managed || item.config.kind != "http" {
                        return Err(blocked());
                    }
                    prefs.modules.get_mut(&id).ok_or_else(invalid)?.token =
                        token.as_str().ok_or_else(invalid)?.trim().to_owned();
                }
                if let Some(enabled) = b.get("enabled") {
                    let enabled = enabled.as_bool().ok_or_else(invalid)?;
                    if !enabled && prefs.default_source.as_ref() == Some(&id) {
                        prefs.default_source = None;
                    }
                    change.enabled = Some(enabled);
                }
                target = id;
                "update"
            }
            _ => return Err(ApiError::missing()),
        };
        if let Some(package) = package {
            prefs.modules.get_mut(&target).ok_or_else(invalid)?.package = Some(package);
        }
        if let Some(flag) = b.get("default") {
            if flag.as_bool() != Some(true) || target.is_empty() || action == "remove" {
                return Err(invalid());
            }
            prefs.default_source = Some(target.clone());
        }
        let registry = self.clone();
        let previous = old.clone();
        let next = tokio::task::spawn_blocking(move || {
            let file = if reload {
                registry.policy.file()?
            } else {
                previous.file.clone()
            };
            registry.policy.load(file, prefs, Some(&previous), reload)
        })
        .await
        .map_err(|_| invalid())?
        .map_err(|_| ApiError::new(409, "INVALID_SOURCE_CONFIGURATION"))?;
        if action == "folder_add" && next.item(&target)?.source.is_none() {
            return Err(ApiError::new(409, "FOLDER_UNAVAILABLE"));
        }
        if b.get("default").is_some() && next.catalog.default.as_ref() != Some(&target) {
            return Err(invalid());
        }
        let mut probes = Vec::new();
        for item in &next.items {
            let previous = old
                .item(&item.config.id)
                .ok()
                .and_then(|i| i.source.as_ref());
            match item.source.as_ref().map(|s| &s.driver) {
                Some(Driver::Local(l)) if previous.is_none() && !l.root().is_dir() => {
                    return Err(ApiError::new(409, "LIBRARY_NOT_MOUNTED"));
                }
                Some(Driver::Http(r)) if !matches!(previous.map(|s|&s.driver),Some(Driver::Http(prev)) if Arc::ptr_eq(r,prev)) =>
                {
                    probes.push(r.clone());
                }
                None if target == item.config.id
                    && item.managed
                    && item.config.kind == "http"
                    && b.get("token").is_some() =>
                {
                    let m = &next.prefs.modules[&target];
                    probes.push(Arc::new(
                        Remote::new(
                            target.clone(),
                            &m.origin,
                            m.token.clone(),
                            item.config.timeout_ms.unwrap_or(15000),
                        )
                        .map_err(|_| invalid())?,
                    ));
                }
                _ => {}
            }
        }
        // Verify changed connections before touching either the database or
        // live catalog. Unchanged unavailable modules do not block other edits.
        for batch in probes.chunks(4) {
            futures_util::future::try_join_all(
                batch.iter().map(|remote| remote.capabilities(true)),
            )
            .await?;
        }
        let body = serde_json::to_string(&next.prefs).map_err(|_| invalid())?;
        self.store
            .call(move |c| {
                transaction(c, |c| {
                    c.execute(
                        "INSERT OR REPLACE INTO source_settings VALUES (1,?)",
                        [body],
                    )?;
                    c.execute(
                        "INSERT INTO admin_events(at,actor,action,target) VALUES (?,?,?,?)",
                        params![db::now(), actor, action, target],
                    )?;
                    Ok(())
                })
            })
            .await?;
        let next = Arc::new(next);
        *self.active.write().unwrap() = next.clone();
        for source in &old.catalog.sources {
            if !next
                .catalog
                .sources
                .iter()
                .any(|s| s.driver.same_instance(&source.driver))
            {
                source.stream_access.revoke();
            }
        }
        self.policy.start(&next, Some(&old));
        self.changed.send_replace(());
        Ok(next.inventory(&self.policy))
    }
}

async fn probe_reply(r: &Remote, start: Instant) -> Result<Value> {
    let caps = r.capabilities(true).await?;
    Ok(
        json!({"available":true,"apiVersion":1,"capabilities":caps,"latencyMs":start.elapsed().as_millis()}),
    )
}
