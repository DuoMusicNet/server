//! Account-scoped Connect v1 coordinator. Only a single-output listener's
//! resumable queue survives the connection. Devices and commands are ephemeral.
mod jam;
mod output;
use crate::{
    auth::{self, Auth, User},
    db::{self, Store},
    error::{ApiError, Result},
};
use axum::{
    extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
    http::HeaderMap,
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
pub(crate) use output::StreamPermit;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch};

const MAX_MESSAGE: usize = 2 * 1024 * 1024;
const STALE_MS: i64 = 20000;
const COMMAND_MS: i64 = 5000;
const MAX_QUEUE_STORAGE: usize = 16 * 1024 * 1024;
#[derive(Clone)]
struct Options {
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    interval: Duration,
    public_url: String,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            now: Arc::new(db::now),
            interval: Duration::from_secs(5),
            public_url: String::new(),
        }
    }
}
#[derive(Clone)]
pub struct Connect {
    inner: Arc<Mutex<Hub>>,
    store: Store,
    origins: Arc<Vec<String>>,
    options: Options,
}
#[derive(Clone, Debug)]
enum Closing {
    Terminate,
    Close(u16, &'static str),
}
struct Queued {
    message: Message,
    _permit: OwnedSemaphorePermit,
}
#[derive(Clone)]
struct Outbox {
    tx: mpsc::Sender<Queued>,
    close: watch::Sender<Option<Closing>>,
    budget: Arc<Semaphore>,
}
impl Outbox {
    fn send(&self, message: Message) {
        if self.close.borrow().is_some() {
            return;
        }
        let size = match &message {
            Message::Text(v) => v.len(),
            Message::Binary(v) => v.len(),
            _ => 1,
        };
        let permit = self.budget.clone().try_acquire_many_owned(size as u32);
        if let Ok(permit) = permit
            && self
                .tx
                .try_send(Queued {
                    message,
                    _permit: permit,
                })
                .is_ok()
        {
            return;
        }
        self.stop(Closing::Terminate);
    }
    fn json(&self, value: Value) {
        self.send(Message::Text(value.to_string().into()));
    }
    fn stop(&self, reason: Closing) {
        if self.close.borrow().is_none() {
            self.close.send_replace(Some(reason));
        }
    }
    fn open(&self) -> bool {
        self.close.borrow().is_none()
    }
}
struct Peer {
    id: String,
    user: String,
    username: String,
    route: &'static str,
    digest: String,
    out: Outbox,
    opened_at: i64,
    pong_at: i64,
    rate_at: i64,
    count: u32,
    role: Option<String>,
    access: crate::catalog::Access,
    include_idle: bool,
    watch_sources: bool,
    device_key: String,
    instance_id: String,
    platform: String,
    name: String,
    capabilities: Vec<&'static str>,
    state: Option<Value>,
    queue: Option<Value>,
    queue_bytes: usize,
    updated_at: i64,
    sequence: u64,
    visible: bool,
    seen: VecDeque<String>,
}
impl Peer {
    fn controller(&self) -> bool {
        matches!(self.role.as_deref(), Some("controller" | "both"))
    }
    fn player(&self) -> bool {
        matches!(self.role.as_deref(), Some("player" | "both"))
    }
    fn idle(&self, now: i64) -> bool {
        self.player()
            && self.capabilities.contains(&"idle")
            && self.capabilities.contains(&"playQueue")
            && self.state.is_none()
            && self.updated_at > 0
            && now - self.updated_at < STALE_MS
            && self.out.open()
    }
    fn live(&self, now: i64) -> bool {
        self.player() && self.state.is_some() && now - self.updated_at < STALE_MS && self.out.open()
    }
    fn device(&self) -> Value {
        json!({"id":self.id,"instanceId":self.instance_id,"name":self.name,"platform":self.platform,"capabilities":self.capabilities,"state":self.state})
    }
}
#[derive(Clone)]
struct Pending {
    controller: String,
    client_id: String,
    target: String,
    action: String,
    track_id: String,
    state_sequence: u64,
    expires_at: i64,
}
struct Hub {
    jams: jam::Rooms,
    outputs: output::Outputs,
    peers: HashMap<String, Peer>,
    reports: HashMap<String, Listening>,
    order: Vec<String>,
    pending: HashMap<String, Pending>,
    closed: bool,
    public_url: String,
}
/// Web players that have no Connect permission may publish their own state.
/// These records are never inserted into the command/queue/device graph.
struct Listening {
    output: String,
    user: String,
    digest: String,
    updated: i64,
    data: Value,
}
struct Registration {
    id: String,
    rx: mpsc::Receiver<Queued>,
    close: watch::Receiver<Option<Closing>>,
}
impl Connect {
    pub fn new(auth: &Auth, origins: Vec<String>, public_url: String) -> Self {
        Self::with_options(
            auth.store.clone(),
            origins,
            Options {
                public_url,
                ..Options::default()
            },
        )
    }
    fn with_options(store: Store, origins: Vec<String>, options: Options) -> Self {
        let inner = Arc::new(Mutex::new(Hub {
            jams: jam::Rooms::default(),
            outputs: output::Outputs::default(),
            peers: HashMap::new(),
            reports: HashMap::new(),
            order: vec![],
            pending: HashMap::new(),
            closed: false,
            public_url: options.public_url.clone(),
        }));
        let connect = Self {
            inner,
            store,
            origins: Arc::new(origins),
            options,
        };
        let weak: Weak<Mutex<Hub>> = Arc::downgrade(&connect.inner);
        let store = connect.store.clone();
        let options = connect.options.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(options.interval);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            timer.tick().await;
            loop {
                timer.tick().await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let mut hub = inner.lock().await;
                if hub.closed {
                    break;
                }
                hub.refresh(&store, None, (options.now)()).await;
                hub.sweep((options.now)());
            }
        });
        connect
    }
    pub fn for_relay(&self, origin: &str) -> Self {
        let mut value = self.clone();
        value.origins = Arc::new(vec![origin.to_owned()]);
        value
    }
    pub(crate) fn for_direct(&self, origin: &str, web: &str) -> Self {
        let mut value = self.clone();
        value.origins = Arc::new(vec![origin.to_owned(), web.to_owned()]);
        value
    }
    /// Browser mutations and WebSockets use the same origin policy. With
    /// no configured public URL, only the origin serving this page is valid.
    pub(crate) fn browser_origin(&self, headers: &HeaderMap) -> bool {
        let Some(value) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        if !self.origins.is_empty() {
            return self.origins.iter().any(|s| s == value);
        }
        let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        ["http://", "https://"].iter().any(|prefix| {
            value
                .strip_prefix(prefix)
                .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
        })
    }
    pub async fn upgrade(
        &self,
        auth: &Auth,
        headers: HeaderMap,
        upgrade: WebSocketUpgrade,
    ) -> Result<Response> {
        let allowed = match headers.get("origin") {
            Some(_) => self.browser_origin(&headers),
            None => headers.contains_key("authorization"),
        };
        if !allowed {
            return Err(ApiError::new(403, "CONNECT_ORIGIN_FORBIDDEN"));
        }
        // The regular SQLite authority is used, never playbackAccess or another DB.
        let user = auth.authenticate(&headers).await?;
        if !user.access.connect {
            return Err(ApiError::new(403, "CONNECT_FORBIDDEN"));
        }
        let registration = self
            .register(user, auth::digest(&auth.session_token(&headers)))
            .await?;
        if let Some(peer) = self.inner.lock().await.peers.get_mut(&registration.id) {
            peer.route = if auth.direct_origin.is_some() {
                "direct"
            } else if auth.relayed {
                "relay"
            } else {
                "local"
            };
        }
        let failed = self.clone();
        let failed_id = registration.id.clone();
        let running = self.clone();
        Ok(upgrade
            .max_message_size(MAX_MESSAGE)
            .max_frame_size(MAX_MESSAGE)
            .max_write_buffer_size(MAX_MESSAGE)
            .on_failed_upgrade(move |_| {
                tokio::spawn(async move {
                    failed.disconnect(&failed_id).await;
                });
            })
            .on_upgrade(move |socket| running.serve(socket, registration)))
    }
    async fn register(&self, user: User, digest: String) -> Result<Registration> {
        let mut hub = self.inner.lock().await;
        if hub.closed {
            return Err(ApiError::new(503, "CONNECT_UNAVAILABLE"));
        }
        if hub.peers.len() >= 512 || hub.peers.values().filter(|p| p.user == user.id).count() >= 16
        {
            return Err(ApiError::new(429, "CONNECT_LIMIT_REACHED"));
        }
        let (tx, rx) = mpsc::channel(32);
        let (close, close_rx) = watch::channel(None);
        let id = uuid::Uuid::new_v4().to_string();
        let now = (self.options.now)();
        hub.order.push(id.clone());
        hub.peers.insert(
            id.clone(),
            Peer {
                id: id.clone(),
                user: user.id,
                username: user.username,
                route: "local",
                digest,
                out: Outbox {
                    tx,
                    close,
                    budget: Arc::new(Semaphore::new(MAX_MESSAGE)),
                },
                opened_at: now,
                pong_at: now,
                rate_at: now,
                count: 0,
                role: None,
                access: user.access,
                include_idle: false,
                watch_sources: false,
                device_key: String::new(),
                instance_id: String::new(),
                platform: String::new(),
                name: String::new(),
                capabilities: vec![],
                state: None,
                queue: None,
                queue_bytes: 0,
                updated_at: 0,
                sequence: 0,
                visible: false,
                seen: VecDeque::new(),
            },
        );
        Ok(Registration {
            id,
            rx,
            close: close_rx,
        })
    }
    async fn serve(self, socket: WebSocket, mut registration: Registration) {
        let (mut sink, mut stream) = socket.split();
        let id = &registration.id;
        let reason = {
            let read = async {
                while let Some(Ok(message)) = stream.next().await {
                    match message {
                        Message::Text(raw) => self.message(id, raw.as_str()).await,
                        Message::Binary(_) => {
                            self.inner
                                .lock()
                                .await
                                .stop(id, Closing::Close(1008, "Rate or format"));
                            break;
                        }
                        Message::Pong(_) => {
                            if let Some(p) = self.inner.lock().await.peers.get_mut(id) {
                                p.pong_at = (self.options.now)();
                            }
                        }
                        Message::Ping(data) => {
                            if let Some(p) = self.inner.lock().await.peers.get(id) {
                                p.out.send(Message::Pong(data));
                            }
                        }
                        Message::Close(_) => break,
                    }
                }
            };
            let write = async {
                while let Some(queued) = registration.rx.recv().await {
                    let sent =
                        tokio::time::timeout(Duration::from_secs(5), sink.send(queued.message))
                            .await;
                    if !matches!(sent, Ok(Ok(()))) {
                        break;
                    }
                }
            };
            tokio::select! {biased; _=registration.close.changed()=>registration.close.borrow().clone(),_=read=>None,_=write=>None}
        };
        let reason = reason.or_else(|| registration.close.borrow().clone());
        if let Some(Closing::Close(code, reason)) = reason {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                sink.send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                }))),
            )
            .await;
        }
        self.disconnect(id).await;
    }
    async fn message(&self, id: &str, raw: &str) {
        let mut hub = self.inner.lock().await;
        let Some(user) = hub.peers.get(id).map(|p| p.user.clone()) else {
            return;
        };
        let message = serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .unwrap_or(Value::Null);
        // A room event may be delivered to people other than the sender.
        // Confirm their membership before emitting metadata or accepting controls.
        let scope = if message["type"] == "jam" && message["action"] != "clock" {
            None
        } else {
            Some(user.as_str())
        };
        hub.refresh(&self.store, scope, (self.options.now)()).await;
        let now = (self.options.now)();
        let Some(peer) = hub.peers.get_mut(id) else {
            return;
        };
        if now - peer.rate_at > 1000 {
            peer.rate_at = now;
            peer.count = 0;
        }
        peer.count += 1;
        if peer.count > 40 {
            hub.stop(id, Closing::Close(1008, "Rate or format"));
            return;
        }
        if hub.message(id, &message, raw.len(), now).is_err() {
            hub.stop(id, Closing::Close(1008, "Invalid connect message"));
        } else if message["type"] == "state" {
            hub.remember(&self.store, id, now).await;
        }
    }
    async fn disconnect(&self, id: &str) {
        let mut hub = self.inner.lock().await;
        if let Some(user) = hub.peers.get(id).map(|p| p.user.clone()) {
            hub.refresh(&self.store, Some(&user), (self.options.now)())
                .await;
        }
        hub.remove(id, (self.options.now)());
    }
    pub async fn observes(&self, source: &str) -> bool {
        self.inner
            .lock()
            .await
            .peers
            .values()
            .any(|p| p.watch_sources && p.out.open() && p.access.allows(source))
    }
    /// Send only an invalidation, never an inventory or any source identifiers.
    /// Each subscriber re-reads its own authorized view through the normal API.
    pub async fn sources_changed(&self) {
        let event = Message::Text(r#"{"type":"sourcesChanged"}"#.into());
        let hub = self.inner.lock().await;
        for peer in hub
            .peers
            .values()
            .filter(|p| p.watch_sources && p.out.open())
        {
            peer.out.send(event.clone());
        }
    }
    pub async fn report(
        &self,
        user: &User,
        digest: String,
        route: &str,
        body: Value,
    ) -> Result<Value> {
        if user.access.connect {
            return Err(ApiError::new(403, "USE_CONNECT"));
        }
        let invalid = || ApiError::invalid("Invalid playback state.");
        let key = body["deviceId"]
            .as_str()
            .filter(|v| v.len() == 32 && v.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(invalid)?;
        let slot = auth::digest(&format!("{digest}:{key}"));
        let now = (self.options.now)();
        let mut hub = self.inner.lock().await;
        if body.get("state") == Some(&Value::Null) {
            hub.outputs
                .report(&user.id, &digest, &slot, &Value::Null, now)?;
            hub.reports.remove(&slot);
            return Ok(json!({"ok":true}));
        }
        if !hub.reports.contains_key(&slot)
            && (hub.reports.len() >= 256
                || hub.reports.values().filter(|r| r.user == user.id).count() >= 16)
        {
            return Err(ApiError::new(429, "ACTIVITY_LIMIT"));
        }
        let s = &body["state"];
        let t = track(&s["track"], "").map_err(|_| invalid())?;
        user.access.check(t["id"].as_str().ok_or_else(invalid)?)?;
        let duration = seconds(&s["duration"]).ok_or_else(invalid)?;
        let position = seconds(&s["position"]).ok_or_else(invalid)?;
        let playing = s["playing"].as_bool().ok_or_else(invalid)?;
        let first = hub
            .reports
            .get(&slot)
            .map_or(now, |r| r.data["connectedAt"].as_i64().unwrap_or(now));
        let data = json!({"id":&slot[..24],"username":user.username,
            "device":"DuoMusic Web","platform":"web","route":route,
            "playing":playing,"buffering":s["buffering"]==true,
            "position":if duration==0.0 {position}else{position.min(duration)},"duration":duration,
            "updatedAt":now,"connectedAt":first,"track":{"title":t["title"],"artist":t["artist"],
            "album":t["album"],"coverUrl":t["coverUrl"]}});
        let output = hub.outputs.report(&user.id, &digest, &slot, s, now)?;
        hub.outputs
            .remember_report(&self.store, &user.id, &output, &digest, s, now)
            .await;
        hub.reports.insert(
            slot,
            Listening {
                output,
                user: user.id.clone(),
                digest,
                updated: now,
                data,
            },
        );
        Ok(json!({"ok":true}))
    }

    /// Only current player samples, never a user's queue, session credential or history.
    /// The caller checks the owner's grant. Guests can see their own devices only.
    pub async fn dashboard(&self, viewer: &str, owner: bool) -> Value {
        let hub = self.inner.lock().await;
        let now = (self.options.now)();
        let mut items = Vec::new();
        let mut devices = 0;
        for id in &hub.order {
            let Some(p) = hub.peers.get(id) else { continue };
            if (!owner && p.user != viewer) || p.role.is_none() || !p.out.open() {
                continue;
            }
            devices += 1;
            if !p.live(now) {
                continue;
            }
            let Some(sample) = p.state.as_ref() else {
                continue;
            };
            let track = &sample["track"];
            let art = track["coverUrl"].as_str().and_then(|v| {
                let path = v.strip_prefix(&hub.public_url).unwrap_or(v);
                crate::library::local_image(path).then_some(path)
            });
            items.push(json!({"id":p.id,"username":p.username,"own":p.user==viewer,
                "device":p.name,"platform":p.platform,"route":p.route,
                "playing":sample["playing"],"buffering":sample["buffering"],
                "position":sample["position"],"duration":sample["duration"],
                "updatedAt":p.updated_at,"connectedAt":p.opened_at,
                "track":{"title":track["title"],"artist":track["artist"],"album":track["album"],"coverUrl":art}}));
        }
        for r in hub
            .reports
            .values()
            .filter(|r| (owner || r.user == viewer) && now - r.updated < STALE_MS)
        {
            let mut item = r.data.clone();
            item["own"] = json!(r.user == viewer);
            items.push(item);
            devices += 1;
        }
        json!({"items":items,"scope":if owner{"server"}else{"self"},"devices":devices,"serverTime":now})
    }

    /// The general overview exposes counts only.
    pub async fn activity(&self) -> Value {
        let hub = self.inner.lock().await;
        let now = (self.options.now)();
        let peers = hub
            .peers
            .values()
            .filter(|p| p.role.is_some() && p.out.open());
        let reports = hub.reports.values().filter(|r| now - r.updated < STALE_MS);
        let clients = peers.clone().count() + reports.clone().count();
        let players = peers.clone().filter(|p| p.live(now)).count() + reports.clone().count();
        let playing = peers
            .filter(|p| p.live(now) && p.state.as_ref().is_some_and(|s| s["playing"] == true))
            .count()
            + reports.filter(|r| r.data["playing"] == true).count();
        json!({"clients":clients,"players":players,"playing":playing})
    }
    pub async fn drain(&self) {
        self.inner.lock().await.drain();
    }
    pub async fn close(&self) {
        let mut hub = self.inner.lock().await;
        hub.closed = true;
        hub.drain();
    }
}

impl Hub {
    fn drain(&mut self) {
        for p in self.peers.values() {
            p.out.stop(Closing::Close(1012, "Service restart"));
        }
        self.pending.clear();
        self.jams = jam::Rooms::default();
        self.reports.clear();
        self.outputs.reset();
        self.peers.clear();
        self.order.clear();
    }
    async fn refresh(&mut self, store: &Store, user: Option<&str>, now: i64) {
        let selected: Vec<(String, String)> = self
            .peers
            .values()
            .filter(|p| user.is_none_or(|u| p.user == u))
            .map(|p| (p.id.clone(), p.digest.clone()))
            .collect();
        self.reports.retain(|_, r| now - r.updated < STALE_MS);
        self.outputs.prune(now);
        if selected.is_empty() && self.reports.is_empty() && !self.outputs.has_seats() {
            return;
        }
        let mut digests: HashSet<String> = selected.iter().map(|(_, d)| d.clone()).collect();
        // Full expiry and name reconciliation runs on the five-second sweep.
        // Individual messages check only that account's connected peers.
        if user.is_none() {
            digests.extend(self.reports.values().map(|r| r.digest.clone()));
            digests.extend(self.outputs.sessions());
        }
        let valid = store
            .call(move |c| {
                let mut query = c.prepare_cached(
                    "SELECT s.digest,COALESCE(g.username,u.username)
                FROM sessions s JOIN users u ON u.id=s.user_id
                LEFT JOIN linked_sessions l ON l.digest=s.digest
                LEFT JOIN local_grants g ON g.id=l.grant_id
                WHERE s.expires_at>? AND s.digest IN(SELECT value FROM json_each(?))
                AND (l.digest IS NULL OR g.state='active')",
                )?;
                Ok(query
                    .query_map(rusqlite::params![now, json!(digests).to_string()], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<HashMap<_, _>, _>>()?)
            })
            .await;
        if user.is_none() {
            if let Ok(names) = &valid {
                self.outputs.retain_valid(names)
            }
            self.reports.retain(|_, r| {
                if let Some(name) = valid.as_ref().ok().and_then(|v| v.get(&r.digest)) {
                    r.data["username"] = json!(name);
                    true
                } else {
                    false
                }
            });
        }
        for (id, digest) in selected {
            match &valid {
                Ok(names) => {
                    if let Some(name) = names.get(&digest) {
                        if let Some(peer) = self.peers.get_mut(&id) {
                            peer.username.clone_from(name);
                        }
                    } else {
                        self.stop(&id, Closing::Close(4001, "Session expired"))
                    }
                }
                Err(_) => self.stop(&id, Closing::Close(1011, "Authorization unavailable")),
            }
        }
        // Remove revoked peers before any broadcast or command can target them.
        let closed: Vec<_> = self
            .peers
            .values()
            .filter(|p| !p.out.open() && user.is_none_or(|u| p.user == u))
            .map(|p| p.id.clone())
            .collect();
        for id in closed {
            self.remove(&id, now);
        }
    }
    fn stop(&self, id: &str, reason: Closing) {
        if let Some(p) = self.peers.get(id) {
            p.out.stop(reason);
        }
    }
    #[cfg(test)]
    fn devices(&self, user: &str, now: i64) -> Vec<Value> {
        self.peers
            .values()
            .filter(|p| p.user == user && p.live(now))
            .map(Peer::device)
            .collect()
    }
    fn send_devices(&self, viewer: &Peer, now: i64) {
        // A v1 controller not opting into idle devices always gets a non-null
        // state. Dual-role installations never appear as their own output.
        let items: Vec<_> = self
            .order
            .iter()
            .filter_map(|id| self.peers.get(id))
            .filter(|p| {
                p.user == viewer.user
                    && p.id != viewer.id
                    && (p.live(now) || viewer.include_idle && p.idle(now))
            })
            .map(Peer::device)
            .collect();
        viewer
            .out
            .json(json!({"type":"devices","items":items,"serverTime":now,
                "playbackMode":self.outputs.mode(&viewer.user),"activeDeviceId":self.outputs.focus(&viewer.user)}));
    }
    fn broadcast(&self, user: &str, now: i64) {
        for p in self
            .peers
            .values()
            .filter(|p| p.user == user && p.controller())
        {
            self.send_devices(p, now);
        }
    }
    fn finish(&mut self, id: &str, result: Value) {
        let Some(item) = self.pending.remove(id) else {
            return;
        };
        if let Some(controller) = self.peers.get(&item.controller) {
            let mut value = json!({"type":"result","id":item.client_id});
            value
                .as_object_mut()
                .unwrap()
                .extend(result.as_object().unwrap().clone());
            controller.out.json(value);
        }
    }
    fn remove(&mut self, id: &str, now: i64) {
        let Some(peer) = self.peers.remove(id) else {
            return;
        };
        self.outputs.disconnected(&peer.user, id);
        self.jams.disconnect(id, &self.peers, now);
        self.order.retain(|i| i != id);
        let pending: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, p)| p.target == id || p.controller == id)
            .map(|(id, p)| (id.clone(), p.target == peer.id))
            .collect();
        for (id, target) in pending {
            if target {
                self.finish(&id, json!({"ok":false,"error":"DEVICE_OFFLINE"}));
            } else {
                self.pending.remove(&id);
            }
        }
        self.broadcast(&peer.user, now);
    }
    fn sweep(&mut self, now: i64) {
        self.jams.sweep(&self.peers, now);
        let mut changed = HashSet::new();
        let mut remove = vec![];
        for p in self.peers.values_mut() {
            if !p.out.open()
                || now - p.pong_at >= STALE_MS
                || (p.role.is_none() && now - p.opened_at >= 5000)
            {
                p.out.stop(Closing::Terminate);
                remove.push(p.id.clone());
                continue;
            }
            let visible = p.live(now) || p.idle(now);
            if visible != p.visible {
                p.visible = visible;
                changed.insert(p.user.clone());
            }
            if p.controller() {
                p.out.json(json!({"type":"heartbeat"}));
            }
            p.out.send(Message::Ping(Vec::new().into()));
        }
        for id in remove {
            self.remove(&id, now);
        }
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, p)| p.expires_at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.finish(&id, json!({"ok":false,"error":"DEVICE_TIMEOUT"}));
        }
        for user in changed {
            self.broadcast(&user, now);
        }
    }
    fn message(
        &mut self,
        id: &str,
        m: &Value,
        size: usize,
        now: i64,
    ) -> std::result::Result<(), ()> {
        let peer = self.peers.get(id).ok_or(())?;
        if peer.role.is_none() {
            return self.hello(id, m, now);
        }
        if m["type"] == "jam"
            && peer.controller()
            && peer.player()
            && peer.capabilities.contains(&"jam")
        {
            self.jams
                .dispatch(id, m, &self.peers, &self.outputs, &self.public_url, now);
            return Ok(());
        }
        if peer.access.sources.is_some() {
            // The same scope applies to the current track, queue edits and
            // transfers as to an HTTP playback request.
            for obj in [m, &m["state"], &m["snapshot"]] {
                let track = std::iter::once(&obj["track"])
                    .chain(obj["queue"].as_array().into_iter().flatten());
                if track
                    .filter_map(|v| v["id"].as_str())
                    .any(|x| peer.access.check(x).is_err())
                {
                    if m["type"] == "command" && peer.controller() {
                        peer.out.json(json!({"type":"result","id":text(&m["id"],64),"ok":false,"error":"SOURCE_NOT_FOUND"}));
                        return Ok(());
                    }
                    return Err(());
                }
            }
        }
        match m["type"].as_str() {
            Some("state") if peer.player() => self.state(id, m, size, now),
            Some("command") if peer.controller() => self.command(id, m, size, now),
            Some("ack") if peer.player() => self.ack(id, m, now),
            _ => Err(()),
        }
    }
    fn hello(&mut self, id: &str, m: &Value, now: i64) -> std::result::Result<(), ()> {
        let role = m["role"].as_str().ok_or(())?;
        let mut moved = false;
        if m["type"] != "hello"
            || m["version"] != 1
            || !["player", "controller", "both"].contains(&role)
        {
            return Err(());
        }
        if role == "player" || role == "both" {
            let platform = m["platform"]
                .as_str()
                .filter(|p| ["ios", "android", "desktop", "web"].contains(p))
                .ok_or(())?;
            let key = m["deviceKey"]
                .as_str()
                .filter(|s| identifier(s, 8, 128))
                .ok_or(())?;
            let capabilities = if let Some(c) = m.get("capabilities") {
                let c = c.as_array().filter(|c| c.len() <= 16).ok_or(())?;
                if c.iter()
                    .any(|v| v.as_str().is_none_or(|s| s.encode_utf16().count() > 64))
                {
                    return Err(());
                }
                [
                    "playQueue",
                    "queueControl",
                    "idle",
                    "remoteInput",
                    "output",
                    "handoff",
                    "jam",
                ]
                .into_iter()
                .filter(|name| c.iter().any(|v| v == name))
                .collect()
            } else {
                vec![]
            };
            if capabilities.contains(&"output")
                && (key.len() != 32 || !key.bytes().all(|c| c.is_ascii_hexdigit()))
            {
                return Err(());
            }
            let user = self.peers[id].user.clone();
            let old: Vec<_> = self
                .peers
                .values()
                .filter(|p| p.id != id && p.user == user && p.device_key == key)
                .map(|p| p.id.clone())
                .collect();
            for old in old {
                if role == "both"
                    && capabilities.contains(&"jam")
                    && capabilities.contains(&"output")
                    && self.peers[&old].capabilities.contains(&"jam")
                    && self.outputs.focus(&user).is_none_or(|v| v == old)
                    && m["jamMove"].is_string()
                {
                    moved |= self
                        .jams
                        .move_peer(&old, &self.peers[id], &m["jamMove"], now);
                }
                self.stop(&old, Closing::Close(4000, "Replaced"));
                self.remove(&old, now);
            }
            let peer = self.peers.get_mut(id).ok_or(())?;
            peer.device_key = key.into();
            peer.platform = platform.into();
            peer.capabilities = capabilities;
            peer.name = text(&m["name"], 64).trim().into();
            if peer.name.is_empty() {
                peer.name = match platform {
                    "ios" => "iPhone / iPad",
                    "android" => "Android",
                    "desktop" => "Desktop",
                    _ => "Web",
                }
                .into();
            }
            peer.instance_id = auth::digest(&json!([user, key]).to_string());
        }
        let mode = self.outputs.mode(&self.peers[id].user);
        let peer = self.peers.get_mut(id).ok_or(())?;
        peer.role = Some(role.into());
        peer.include_idle = m["includeIdle"] == true;
        peer.watch_sources = m["watchSources"] == true;
        let mut ready =
            json!({"type":"ready","version":1,"deviceId":id,"serverTime":now,"playbackMode":mode});
        if peer.capabilities.contains(&"jam") {
            ready["jam"] = json!(true);
            if moved {
                ready["jamMoved"] = json!(true);
            }
        }
        peer.out.json(ready);
        if peer.controller() {
            let user = peer.user.clone();
            let out = peer.out.clone();
            self.send_devices(&self.peers[id], now);
            for peer in self
                .peers
                .values()
                .filter(|p| p.id != id && p.user == user && p.live(now))
            {
                if let Some(q) = &peer.queue {
                    out.json(json!({"type":"queue","deviceId":peer.id,"revision":q["revision"],"queue":q["queue"]}));
                }
            }
        }
        if moved {
            self.jams.moved(id, &self.peers, now)
        }
        Ok(())
    }
    fn state(&mut self, id: &str, m: &Value, size: usize, now: i64) -> std::result::Result<(), ()> {
        let s = m.get("state").ok_or(())?;
        let extended = self.peers[id].capabilities.contains(&"queueControl");
        if size > if extended { MAX_MESSAGE - 1024 } else { 16384 } {
            return Err(());
        }
        let stored_bytes: usize = if s.get("queue").is_some() {
            self.peers.values().map(|p| p.queue_bytes).sum()
        } else {
            0
        };
        let mut changed = false;
        let state = if s.is_null() {
            let p = self.peers.get_mut(id).ok_or(())?;
            p.queue = None;
            p.queue_bytes = 0;
            None
        } else {
            let position = seconds(&s["position"]).ok_or(())?;
            let duration = seconds(&s["duration"]).ok_or(())?;
            let playing = s["playing"].as_bool().ok_or(())?;
            let track = track(&s["track"], &self.public_url)?;
            let p = self.peers.get_mut(id).ok_or(())?;
            let mut extra = json!({});
            if extended && !s["queueRevision"].is_null() {
                let revision = s["queueRevision"]
                    .as_str()
                    .filter(|v| identifier(v, 1, 64))
                    .ok_or(())?;
                if s.get("queue").is_some() {
                    let mut q = queue(
                        &json!({"queue":s["queue"],"index":s["queueIndex"]}),
                        &self.public_url,
                    )?;
                    q["revision"] = json!(revision);
                    // A revision identifies an immutable ordered queue, including duplicates.
                    if let Some(old) = &p.queue
                        && old["revision"] == revision
                        && old["queue"] != q["queue"]
                    {
                        return Err(());
                    }
                    changed = p
                        .queue
                        .as_ref()
                        .is_none_or(|old| old["revision"] != revision);
                    let bytes = q.to_string().len();
                    if stored_bytes - p.queue_bytes + bytes > MAX_QUEUE_STORAGE {
                        return Err(());
                    }
                    p.queue_bytes = bytes;
                    p.queue = Some(q);
                }
                let q = p
                    .queue
                    .as_ref()
                    .filter(|q| q["revision"] == revision)
                    .ok_or(())?;
                let index = s["queueIndex"]
                    .as_u64()
                    .filter(|i| (*i as usize) < q["queue"].as_array().unwrap().len())
                    .ok_or(())?;
                if q["queue"][index as usize]["id"] != track["id"] {
                    return Err(());
                }
                let shuffle = s["shuffle"].as_bool().ok_or(())?;
                let repeat = s["repeat"]
                    .as_str()
                    .filter(|v| ["off", "all", "one"].contains(v))
                    .ok_or(())?;
                let volume = s["volume"]
                    .as_f64()
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                    .ok_or(())?;
                let muted = s["muted"].as_bool().ok_or(())?;
                extra = json!({"queueRevision":revision,"queueIndex":index,"shuffle":shuffle,"repeat":repeat,"volume":volume,"muted":muted});
            } else {
                p.queue = None;
                p.queue_bytes = 0;
            }
            p.sequence += 1;
            let mut state = json!({"track":track,"position":if duration==0.0{position}else{position.min(duration)},"duration":duration,"playing":playing,"buffering":s["buffering"]==true,"canNext":s["canNext"]==true,"updatedAt":now,"sequence":p.sequence});
            state
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Some(state)
        };
        let mut state = state;
        let denied = if let Some(current) = state.as_mut() {
            if self.outputs.state(&self.peers[id], current, now).is_err() {
                current["playing"] = json!(false);
                current["buffering"] = json!(false);
                true
            } else {
                false
            }
        } else {
            if self.peers[id].state.is_some() {
                self.outputs.leave(&self.peers[id].user, id);
            }
            false
        };
        let p = self.peers.get_mut(id).ok_or(())?;
        p.updated_at = now;
        p.state = state;
        p.visible = p.live(now) || p.idle(now);
        let user = p.user.clone();
        let update = if changed {
            p.queue.as_ref().map(|q| json!({"type":"queue","deviceId":id,"revision":q["revision"],"queue":q["queue"]}))
        } else {
            None
        };
        if denied {
            self.silence(id, now)
        }
        self.broadcast(&user, now);
        // Full queues travel only on changes and controller connection, never on heartbeats.
        if let Some(update) = update {
            let message: Utf8Bytes = update.to_string().into();
            for c in self
                .peers
                .values()
                .filter(|c| c.user == user && c.id != id && c.controller())
            {
                c.out.send(Message::Text(message.clone()));
            }
        }
        Ok(())
    }
    fn command(
        &mut self,
        id: &str,
        m: &Value,
        size: usize,
        now: i64,
    ) -> std::result::Result<(), ()> {
        let client_id = m["id"]
            .as_str()
            .filter(|s| identifier(s, 1, 64))
            .ok_or(())?;
        let action = m["action"]
            .as_str()
            .filter(|s| {
                [
                    "play",
                    "pause",
                    "next",
                    "previous",
                    "seek",
                    "transfer",
                    "playQueue",
                    "queueEdit",
                    "remoteInput",
                ]
                .contains(s)
            })
            .ok_or(())?;
        if !["playQueue", "queueEdit"].contains(&action) && size > 2048 {
            return Err(());
        }
        let p = self.peers.get_mut(id).ok_or(())?;
        let fail = |code: &str| {
            p.out
                .json(json!({"type":"result","id":client_id,"ok":false,"error":code}))
        };
        if p.seen.iter().any(|s| s == client_id) {
            fail("DUPLICATE_COMMAND");
            return Ok(());
        }
        p.seen.push_back(client_id.into());
        if p.seen.len() > 128 {
            p.seen.pop_front();
        }
        let p = &self.peers[id];
        let fail = |code: &str| {
            p.out
                .json(json!({"type":"result","id":client_id,"ok":false,"error":code}))
        };
        if self.pending.values().filter(|v| v.controller == id).count() >= 8 {
            fail("TOO_MANY_COMMANDS");
            return Ok(());
        }
        let target = m["deviceId"]
            .as_str()
            .and_then(|id| self.peers.get(id))
            .filter(|t| {
                t.id != p.id
                    && t.user == p.user
                    && (t.live(now)
                        || p.include_idle
                            && matches!(action, "playQueue" | "remoteInput")
                            && t.idle(now))
            });
        let Some(target) = target else {
            fail("DEVICE_OFFLINE");
            return Ok(());
        };
        let target_state = target.state.as_ref().unwrap_or(&Value::Null);
        if action == "remoteInput"
            && (!target.capabilities.contains(&"remoteInput")
                || !matches!(
                    m["key"].as_str(),
                    Some("home" | "back" | "down" | "right" | "up" | "left" | "select")
                ))
        {
            fail("UNSUPPORTED_COMMAND");
            return Ok(());
        }
        if !matches!(action, "playQueue" | "remoteInput")
            && m["trackId"] != target_state["track"]["id"]
        {
            fail("TRACK_CHANGED");
            return Ok(());
        }
        let edit = if action == "queueEdit" {
            if !target.capabilities.contains(&"queueControl") || target.queue.is_none() {
                fail("UNSUPPORTED_COMMAND");
                return Ok(());
            }
            if m["queueRevision"] != target_state["queueRevision"] {
                fail("QUEUE_CHANGED");
                return Ok(());
            }
            let Ok(edit) = queue_edit(
                m,
                target.queue.as_ref().unwrap(),
                target_state,
                &self.public_url,
            ) else {
                fail("INVALID_QUEUE");
                return Ok(());
            };
            Some(edit)
        } else {
            None
        };
        let queue = if action == "playQueue" {
            if !target.capabilities.contains(&"playQueue") {
                fail("UNSUPPORTED_COMMAND");
                return Ok(());
            }
            if size > MAX_MESSAGE - 1024 {
                fail("INVALID_QUEUE");
                return Ok(());
            }
            let parsed = queue(m, &self.public_url).and_then(|mut q| {
                q["shuffle"] = json!(m["shuffle"].as_bool().ok_or(())?);
                Ok(q)
            });
            let Ok(queue) = parsed else {
                fail("INVALID_QUEUE");
                return Ok(());
            };
            Some(queue)
        } else {
            None
        };
        if action == "seek"
            && seconds(&m["position"])
                .is_none_or(|v| v > target_state["duration"].as_f64().unwrap())
        {
            fail("INVALID_POSITION");
            return Ok(());
        }
        if self.pending.values().any(|p| {
            p.target == target.id
                && (p.action == "transfer"
                    || action == "transfer"
                    || p.action == "queueEdit"
                    || action == "queueEdit")
        }) {
            fail("DEVICE_BUSY");
            return Ok(());
        }
        let command_id = uuid::Uuid::new_v4().to_string();
        let expires_at = now + COMMAND_MS;
        let track_id = if let Some(q) = &queue {
            q["queue"][q["index"].as_u64().unwrap() as usize]["id"]
                .as_str()
                .unwrap()
        } else {
            m["trackId"].as_str().unwrap_or_default()
        }
        .to_string();
        let mut command =
            json!({"type":"command","id":command_id,"action":action,"expiresAt":expires_at});
        if action == "playQueue" && m["handoff"] == true {
            if !target.capabilities.contains(&"handoff") {
                fail("UNSUPPORTED_COMMAND");
                return Ok(());
            }
            let Some(position) = seconds(&m["position"]) else {
                fail("INVALID_POSITION");
                return Ok(());
            };
            let Some(repeat) = m["repeat"]
                .as_str()
                .filter(|v| matches!(*v, "off" | "all" | "one"))
            else {
                fail("INVALID_QUEUE");
                return Ok(());
            };
            command["handoff"] = json!(true);
            command["position"] = json!(position);
            command["repeat"] = json!(repeat);
            command["playing"] = json!(m["playing"] != false);
        }
        if let Some(q) = queue {
            command
                .as_object_mut()
                .unwrap()
                .extend(q.as_object().unwrap().clone());
        } else if action == "remoteInput" {
            command["key"] = m["key"].clone();
        } else {
            command["trackId"] = m["trackId"].clone();
        }
        if action == "seek" {
            command["position"] = m["position"].clone();
        }
        if let Some(edit) = edit {
            command
                .as_object_mut()
                .unwrap()
                .extend(edit.as_object().unwrap().clone());
        }
        self.pending.insert(
            command_id,
            Pending {
                controller: id.into(),
                client_id: client_id.into(),
                target: target.id.clone(),
                action: action.into(),
                track_id,
                state_sequence: target.sequence,
                expires_at,
            },
        );
        target.out.json(command);
        Ok(())
    }
    fn ack(&mut self, id: &str, m: &Value, now: i64) -> std::result::Result<(), ()> {
        let Some(command_id) = m["id"].as_str() else {
            return Ok(());
        };
        let Some(item) = self
            .pending
            .get(command_id)
            .filter(|p| p.target == id)
            .cloned()
        else {
            return Ok(());
        };
        if now >= item.expires_at {
            self.finish(command_id, json!({"ok":false,"error":"DEVICE_TIMEOUT"}));
            return Ok(());
        }
        if m["ok"] != true {
            self.finish(command_id, json!({"ok":false,"error":"COMMAND_FAILED"}));
            return Ok(());
        }
        let p = self.peers.get(id).ok_or(())?;
        if item.action == "playQueue"
            && p.state.as_ref().map(|s| s["track"]["id"].as_str().unwrap())
                != Some(item.track_id.as_str())
        {
            self.finish(command_id, json!({"ok":false,"error":"COMMAND_FAILED"}));
            return Ok(());
        }
        if item.action == "queueEdit" && p.sequence <= item.state_sequence {
            self.finish(command_id, json!({"ok":false,"error":"COMMAND_FAILED"}));
            return Ok(());
        }
        let mut result = json!({"ok":true});
        if item.action == "transfer" {
            let s = &m["snapshot"];
            let position = seconds(&s["position"]).ok_or(())?;
            let repeat = s["repeat"]
                .as_str()
                .filter(|s| ["off", "all", "one"].contains(s))
                .ok_or(())?;
            let mut snapshot = queue(s, &self.public_url)?;
            snapshot["position"] = json!(position);
            snapshot["repeat"] = json!(repeat);
            if snapshot["queue"][snapshot["index"].as_u64().unwrap() as usize]["id"]
                != item.track_id
            {
                return Err(());
            }
            if p.state
                .as_ref()
                .is_none_or(|s| s["playing"] != false || s["track"]["id"] != item.track_id)
            {
                return Err(());
            }
            for field in ["shuffle", "playing"] {
                if let Some(value) = s[field].as_bool() {
                    snapshot[field] = json!(value)
                }
            }
            result["snapshot"] = snapshot;
            let user = p.user.clone();
            self.outputs.leave(&user, id);
            self.broadcast(&user, now);
        }
        if ["seek", "queueEdit", "playQueue"].contains(&item.action.as_str()) {
            if p.live(now) {
                result["device"] = p.device();
            }
            result["serverTime"] = json!(now);
        }
        self.finish(command_id, result);
        Ok(())
    }
}
// Queue edits are incremental and guarded by both track and revision. No replay after a timeout.
fn queue_edit(
    m: &Value,
    q: &Value,
    state: &Value,
    public_url: &str,
) -> std::result::Result<Value, ()> {
    let op = m["operation"].as_str().ok_or(())?;
    let n = q["queue"].as_array().ok_or(())?.len();
    let current = state["queueIndex"].as_u64().ok_or(())? as usize;
    let index = |key: &str| m[key].as_u64().filter(|i| (*i as usize) < n).ok_or(());
    let mut edit = json!({"operation":op,"queueRevision":m["queueRevision"]});
    match op {
        "append" | "next" => {
            if n >= 1000 {
                return Err(());
            }
            edit["track"] = track(&m["track"], public_url)?;
        }
        "remove" | "jump" => {
            let i = index("from")?;
            if op == "remove" && i as usize <= current {
                return Err(());
            }
            edit["from"] = json!(i);
        }
        "move" => {
            let from = index("from")?;
            let to = index("to")?;
            if from as usize <= current || to as usize <= current {
                return Err(());
            }
            edit["from"] = json!(from);
            edit["to"] = json!(to);
        }
        "clear" => {}
        "shuffle" | "mute" => {
            edit["value"] = json!(m["value"].as_bool().ok_or(())?);
        }
        "repeat" => {
            edit["value"] = json!(
                m["value"]
                    .as_str()
                    .filter(|v| ["off", "all", "one"].contains(v))
                    .ok_or(())?
            );
        }
        "volume" => {
            edit["value"] = json!(
                m["value"]
                    .as_f64()
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                    .ok_or(())?
            );
        }
        _ => return Err(()),
    }
    Ok(edit)
}
fn identifier(s: &str, min: usize, max: usize) -> bool {
    s.len() >= min
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn seconds(v: &Value) -> Option<f64> {
    v.as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0 && *n <= 86400.0)
}
fn text(value: &Value, max: usize) -> String {
    value.as_str().unwrap_or("").chars().take(max).collect()
}
fn track(t: &Value, public_url: &str) -> std::result::Result<Value, ()> {
    let id = t["id"].as_str().ok_or(())?;
    crate::library::reference(id).map_err(|_| ())?;
    let raw = t["coverUrl"].as_str().unwrap_or("");
    let image = if !public_url.is_empty() {
        raw.strip_prefix(public_url).unwrap_or(raw)
    } else {
        raw
    };
    let cover = if crate::library::local_image(image) {
        format!("{public_url}{image}")
    } else {
        String::new()
    };
    let mut row = json!({"id":id,"title":text(&t["title"],256),"artist":text(&t["artist"],256),"album":text(&t["album"],256),"artistId":text(&t["artistId"],160),"albumId":text(&t["albumId"],160),"coverUrl":cover,"duration":seconds(&t["duration"]).unwrap_or(0.0)});
    if t["explicit"] == true {
        row["explicit"] = json!(true)
    }
    Ok(row)
}
fn queue(m: &Value, public_url: &str) -> std::result::Result<Value, ()> {
    let q = m["queue"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 1000)
        .ok_or(())?;
    let index = m["index"]
        .as_f64()
        .filter(|v| v.fract() == 0.0 && *v >= 0.0 && *v < (q.len() as f64))
        .ok_or(())? as usize;
    let tracks = q
        .iter()
        .map(|t| track(t, public_url))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(json!({"queue":tracks,"index":index}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    struct Fixture {
        connect: Connect,
        clock: Arc<AtomicI64>,
    }
    impl Fixture {
        async fn new() -> Self {
            let store = Store::open(":memory:").unwrap();
            let now = db::now();
            store
                .call(move |c| {
                    for name in ["alice", "bobby"] {
                        c.execute(
                            "INSERT INTO users VALUES (?,?,?,'user',0)",
                            rusqlite::params![name, name, "not-used"],
                        )?;
                        c.execute(
                            "INSERT INTO sessions VALUES (?,?,?,?)",
                            rusqlite::params![name, name, now + auth::TTL, now],
                        )?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
            let clock = Arc::new(AtomicI64::new(now));
            let clock_fn = clock.clone();
            let connect = Connect::with_options(
                store,
                vec![],
                Options {
                    now: Arc::new(move || clock_fn.load(Ordering::SeqCst)),
                    interval: Duration::from_secs(3600),
                    public_url: String::new(),
                },
            );
            Self { connect, clock }
        }
        fn now(&self) -> i64 {
            self.clock.load(Ordering::SeqCst)
        }
        fn advance(&self, ms: i64) {
            self.clock.fetch_add(ms, Ordering::SeqCst);
        }
        async fn peer(&self, user: &str, role: &str) -> Registration {
            let r = self
                .connect
                .register(
                    User {
                        id: user.into(),
                        username: user.into(),
                        role: "user".into(),
                        access: Default::default(),
                        expires_at: self.now() + auth::TTL,
                    },
                    user.into(),
                )
                .await
                .unwrap();
            self.send(&r,json!({"type":"hello","version":1,"role":role,"platform":"android","deviceKey":format!("installation_{}",r.id),"capabilities":["playQueue"]})).await;
            r
        }
        async fn send(&self, r: &Registration, value: Value) {
            self.connect.message(&r.id, &value.to_string()).await;
        }
        async fn publish(&self, p: &Registration, playing: bool) {
            self.send(p,json!({"type":"state","state":{"track":song(),"position":42,"duration":180,"playing":playing}})).await;
        }
        async fn sweep(&self) {
            let mut h = self.connect.inner.lock().await;
            h.refresh(&self.connect.store, None, self.now()).await;
            h.sweep(self.now());
        }
    }
    fn song() -> Value {
        json!({"id":"local:t_song","title":"Test","artist":"Artist","duration":180})
    }
    fn take(r: &mut Registration, kind: &str) -> Value {
        while let Ok(q) = r.rx.try_recv() {
            if let Message::Text(s) = q.message {
                let m: Value = serde_json::from_str(&s).unwrap();
                if m["type"] == kind {
                    return m;
                }
            }
        }
        panic!("Missing {kind}");
    }
    fn drain(r: &mut Registration) {
        while r.rx.try_recv().is_ok() {}
    }

    #[tokio::test]
    async fn command_deadline_and_stale_presence_are_independent_of_pongs() {
        let f = Fixture::new().await;
        let mut p = f.peer("alice", "player").await;
        let mut c = f.peer("alice", "controller").await;
        drain(&mut p);
        drain(&mut c);
        f.publish(&p, true).await;
        drain(&mut c);
        f.send(&c,json!({"type":"command","id":"timeout","deviceId":p.id,"trackId":"local:t_song","action":"pause"})).await;
        let cmd = take(&mut p, "command");
        f.advance(5000);
        f.send(&p, json!({"type":"ack","id":cmd["id"],"ok":true}))
            .await;
        assert_eq!(take(&mut c, "result")["error"], "DEVICE_TIMEOUT");
        f.advance(15000);
        // A healthy transport does not make an obsolete playback sample live.
        for peer in f.connect.inner.lock().await.peers.values_mut() {
            peer.pong_at = f.now();
        }
        f.sweep().await;
        assert!(
            f.connect
                .inner
                .lock()
                .await
                .devices("alice", f.now())
                .is_empty()
        );
        f.publish(&p, false).await;
        assert_eq!(
            f.connect.inner.lock().await.devices("alice", f.now()).len(),
            1
        );
    }
    #[tokio::test]
    async fn pending_commands_expire_on_sweep_and_failed_ack_is_explicit() {
        let f = Fixture::new().await;
        let mut p = f.peer("alice", "player").await;
        let mut c = f.peer("alice", "controller").await;
        drain(&mut p);
        drain(&mut c);
        f.publish(&p, true).await;
        drain(&mut c);
        f.send(&c,json!({"type":"command","id":"no_ack","deviceId":p.id,"trackId":"local:t_song","action":"pause"})).await;
        take(&mut p, "command");
        f.advance(5000);
        f.sweep().await;
        assert_eq!(take(&mut c, "result")["error"], "DEVICE_TIMEOUT");
        f.send(&c,json!({"type":"command","id":"failed","deviceId":p.id,"trackId":"local:t_song","action":"play"})).await;
        let cmd = take(&mut p, "command");
        f.send(&p, json!({"type":"ack","id":cmd["id"],"ok":false}))
            .await;
        assert_eq!(take(&mut c, "result")["error"], "COMMAND_FAILED");
    }
    #[tokio::test]
    async fn revocation_is_checked_on_messages_and_sweeps() {
        let f = Fixture::new().await;
        let mut p = f.peer("alice", "player").await;
        let c = f.peer("alice", "controller").await;
        let mut other = f.peer("bobby", "controller").await;
        drain(&mut p);
        f.publish(&p, true).await;
        f.connect
            .store
            .call(|c| {
                c.execute("DELETE FROM sessions WHERE digest='alice'", [])?;
                Ok(())
            })
            .await
            .unwrap();
        f.send(&p, json!({"type":"state","state":null})).await;
        assert!(matches!(*p.close.borrow(), Some(Closing::Close(4001, _))));
        assert!(matches!(*c.close.borrow(), Some(Closing::Close(4001, _))));
        assert!(other.close.borrow().is_none());
        f.connect
            .store
            .call(|c| {
                c.execute("DELETE FROM users WHERE id='bobby'", [])?;
                Ok(())
            })
            .await
            .unwrap();
        f.sweep().await;
        assert!(matches!(
            *other.close.borrow(),
            Some(Closing::Close(4001, _))
        ));
        drain(&mut other);
    }
    #[tokio::test]
    async fn silent_socket_and_missing_hello_are_removed() {
        let f = Fixture::new().await;
        let r = f
            .connect
            .register(
                User {
                    id: "alice".into(),
                    username: "alice".into(),
                    role: "user".into(),
                    access: Default::default(),
                    expires_at: f.now() + 100000,
                },
                "alice".into(),
            )
            .await
            .unwrap();
        f.advance(5000);
        f.sweep().await;
        assert!(matches!(*r.close.borrow(), Some(Closing::Terminate)));
        let p = f.peer("alice", "player").await;
        f.publish(&p, true).await;
        f.advance(STALE_MS);
        f.sweep().await;
        assert!(matches!(*p.close.borrow(), Some(Closing::Terminate)));
        assert!(f.connect.inner.lock().await.peers.is_empty());
    }
    #[tokio::test]
    async fn drain_reconnects_clients_without_closing_the_coordinator() {
        let f = Fixture::new().await;
        let p = f.peer("alice", "player").await;
        f.publish(&p, true).await;
        f.connect.drain().await;
        assert!(matches!(*p.close.borrow(), Some(Closing::Close(1012, _))));
        assert!(
            f.connect
                .inner
                .lock()
                .await
                .devices("alice", f.now())
                .is_empty()
        );
        let new = f.peer("alice", "player").await;
        f.publish(&new, true).await;
        assert_eq!(
            f.connect.inner.lock().await.devices("alice", f.now()).len(),
            1
        );
    }
    #[tokio::test]
    async fn global_and_account_admission_limits_are_atomic() {
        let f = Fixture::new().await;
        let mut reservations = vec![];
        for i in 0..512 {
            let user = format!("account{}", i / 16);
            reservations.push(
                f.connect
                    .register(
                        User {
                            id: user.clone(),
                            username: user.clone(),
                            role: "user".into(),
                            access: Default::default(),
                            expires_at: f.now() + 100000,
                        },
                        user,
                    )
                    .await
                    .unwrap(),
            );
            if i == 15 {
                let e = f
                    .connect
                    .register(
                        User {
                            id: "account0".into(),
                            username: "account0".into(),
                            role: "user".into(),
                            access: Default::default(),
                            expires_at: f.now() + 100000,
                        },
                        "account0".into(),
                    )
                    .await
                    .err()
                    .unwrap();
                assert_eq!(e.status, 429);
            }
        }
        let e = f
            .connect
            .register(
                User {
                    id: "new_account".into(),
                    username: "new".into(),
                    role: "user".into(),
                    access: Default::default(),
                    expires_at: f.now() + 100000,
                },
                "new".into(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(e.status, 429);
        f.connect.close().await;
        assert!(
            reservations
                .iter()
                .all(|p| matches!(*p.close.borrow(), Some(Closing::Close(1012, _))))
        );
        let e = f
            .connect
            .register(
                User {
                    id: "alice".into(),
                    username: "alice".into(),
                    role: "user".into(),
                    access: Default::default(),
                    expires_at: f.now() + 100000,
                },
                "alice".into(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(e.status, 503);
    }
    #[tokio::test]
    async fn pending_and_seen_limits_reject_repeats_and_forged_ack() {
        let f = Fixture::new().await;
        let mut p = f.peer("alice", "player").await;
        let mut c = f.peer("alice", "controller").await;
        let stranger = f.peer("bobby", "player").await;
        drain(&mut p);
        drain(&mut c);
        f.publish(&p, true).await;
        drain(&mut c);
        for i in 0..8 {
            f.send(&c,json!({"type":"command","id":format!("c{i}"),"deviceId":p.id,"trackId":"local:t_song","action":"pause"})).await;
        }
        f.send(&c,json!({"type":"command","id":"overflow","deviceId":p.id,"trackId":"local:t_song","action":"pause"})).await;
        assert_eq!(take(&mut c, "result")["error"], "TOO_MANY_COMMANDS");
        let command = take(&mut p, "command");
        f.send(
            &stranger,
            json!({"type":"ack","id":command["id"],"ok":true}),
        )
        .await;
        assert_eq!(f.connect.inner.lock().await.pending.len(), 8);
        f.send(&c,json!({"type":"command","id":"c0","deviceId":p.id,"trackId":"local:t_song","action":"pause"})).await;
        assert_eq!(take(&mut c, "result")["error"], "DUPLICATE_COMMAND");
        f.connect.disconnect(&p.id).await;
        for _ in 0..8 {
            assert_eq!(take(&mut c, "result")["error"], "DEVICE_OFFLINE");
        }
        assert!(f.connect.inner.lock().await.pending.is_empty());
    }
    #[tokio::test]
    async fn transfer_locks_the_source_until_confirmation() {
        let f = Fixture::new().await;
        let mut p = f.peer("alice", "player").await;
        let mut c = f.peer("alice", "controller").await;
        drain(&mut p);
        drain(&mut c);
        f.publish(&p, true).await;
        drain(&mut c);
        f.send(&c,json!({"type":"command","id":"transfer","deviceId":p.id,"trackId":"local:t_song","action":"transfer"})).await;
        let cmd = take(&mut p, "command");
        f.send(&c,json!({"type":"command","id":"racing_seek","deviceId":p.id,"trackId":"local:t_song","action":"seek","position":100})).await;
        assert_eq!(take(&mut c, "result")["error"], "DEVICE_BUSY");
        f.publish(&p, false).await;
        f.send(&p,json!({"type":"ack","id":cmd["id"],"ok":true,"snapshot":{"queue":[song()],"index":0,"position":42.25,"repeat":"one"}})).await;
        let result = take(&mut c, "result");
        assert_eq!(result["ok"], true);
        assert_eq!(result["snapshot"]["position"], 42.25);
        assert_eq!(result["snapshot"]["repeat"], "one");
    }
    #[tokio::test]
    async fn malformed_messages_and_message_rate_are_bounded() {
        let f = Fixture::new().await;
        let p = f.peer("alice", "player").await;
        for _ in 0..40 {
            f.send(&p, json!({"type":"state","state":null})).await;
        }
        assert!(matches!(*p.close.borrow(), Some(Closing::Close(1008, _))));
        let c = f.peer("bobby", "controller").await;
        f.connect.message(&c.id, "[]").await;
        assert!(matches!(*c.close.borrow(), Some(Closing::Close(1008, _))));
    }
    #[test]
    fn outbox_limits_memory_and_slow_consumers() {
        let (tx, _rx) = mpsc::channel(32);
        let (close, rx) = watch::channel(None);
        let out = Outbox {
            tx,
            close,
            budget: Arc::new(Semaphore::new(MAX_MESSAGE)),
        };
        out.send(Message::Text("x".repeat(MAX_MESSAGE - 10).into()));
        out.send(Message::Text("y".repeat(11).into()));
        assert!(matches!(*rx.borrow(), Some(Closing::Terminate)));
        let (tx, _rx) = mpsc::channel(32);
        let (close, rx) = watch::channel(None);
        let out = Outbox {
            tx,
            close,
            budget: Arc::new(Semaphore::new(MAX_MESSAGE)),
        };
        for _ in 0..33 {
            out.send(Message::Ping(vec![].into()));
        }
        assert!(matches!(*rx.borrow(), Some(Closing::Terminate)));
    }
    #[test]
    fn track_and_queue_normalization_strip_credentials_and_validate_ids() {
        let mut t = song();
        t["token"] = json!("secret");
        t["streamUrl"] = json!("https://example.org/audio?ticket=secret");
        t["coverUrl"] = json!("https://user:password@example.org/a.jpg");
        let out = track(&t, "").unwrap();
        assert!(out.get("token").is_none());
        assert!(out.get("streamUrl").is_none());
        assert_eq!(out["coverUrl"], "");
        t["id"] = json!("https://example.org/audio");
        assert!(track(&t, "").is_err());
        assert!(queue(&json!({"queue":[song()],"index":1.0}), "").is_err());
        assert!(queue(&json!({"queue":[],"index":0}), "").is_err());
        assert!(queue(&json!({"queue":vec![song();1001],"index":0}), "").is_err());
    }
}
