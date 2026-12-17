//! Ephemeral listening rooms. Each socket is authenticated by Connect. Rooms
//! exchange bounded metadata and a media clock, never a stream or a credential.
use super::{Peer, output::Outputs, seconds, track};
use rand::seq::SliceRandom;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const MEMBERS: usize = 24;
const MAX_TRACKS: usize = 500;
const MAX_BYTES: usize = 512 * 1024;
const MAX_ROOMS: usize = 64;
const LIFETIME: i64 = 12 * 60 * 60 * 1000;
const GRACE: i64 = 25_000;
const INVALID: &str = "JAM_INVALID";
const GONE: &str = "JAM_NOT_FOUND";
const DENIED: &str = "JAM_NOT_ALLOWED";
const BUSY: &str = "JAM_LIMIT";
const CHANGED: &str = "JAM_CHANGED";
type Answer<T> = Result<T, &'static str>;
type Peers = HashMap<String, Peer>;

#[derive(Default)]
pub(super) struct Rooms {
    rooms: HashMap<String, Room>,
    attempts: HashMap<String, (i64, usize)>,
}

struct Room {
    id: String,
    code: String,
    host: String,
    owner: String,
    reconnect: String,
    offline_until: Option<i64>,
    speaker: String,
    together: bool,
    open_controls: bool,
    members: Vec<String>,
    banned: HashSet<String>,
    queue: Vec<Value>,
    index: usize,
    playing: bool,
    position: f64,
    anchor: i64,
    revision: u64,
    playlist: u64,
    epoch: u64,
    repeat: &'static str,
    shuffle: bool,
    expires: i64,
    rate: HashMap<String, (i64, u32)>,
}
fn mode(v: &Value) -> Answer<bool> {
    match v.as_str() {
        Some("together") => Ok(true),
        Some("speaker") => Ok(false),
        _ => Err(INVALID),
    }
}
fn parse_repeat(v: &Value) -> Answer<&'static str> {
    match v.as_str() {
        Some("one") => Ok("one"),
        Some("all") => Ok("all"),
        Some("off") | None => Ok("off"),
        _ => Err(INVALID),
    }
}
fn normalized(t: &Value, origin: &str) -> Answer<Value> {
    let mut t = track(t, origin).map_err(|_| INVALID)?;
    if let Some(path) = t["coverUrl"].as_str().and_then(|v| v.strip_prefix(origin)) {
        t["coverUrl"] = json!(path);
    }
    for key in ["artistId", "albumId"] {
        if !t[key]
            .as_str()
            .is_some_and(|s| crate::library::reference(s).is_ok())
        {
            t[key] = json!("")
        }
    }
    Ok(t)
}
fn allowed(peer: &Peer, items: &[Value]) -> bool {
    peer.access.connect
        && items.iter().all(|t| {
            let valid = |id: &str| id.is_empty() || peer.access.check(id).is_ok();
            peer.access.permitted_track(t)
                && valid(t["id"].as_str().unwrap_or(""))
                && valid(t["artistId"].as_str().unwrap_or(""))
                && valid(t["albumId"].as_str().unwrap_or(""))
                && t["coverUrl"]
                    .as_str()
                    .and_then(|url| url.strip_prefix("/api/v1/catalog/artwork/"))
                    .is_none_or(|a| valid(&a.replace("%3A", ":")))
        })
}
fn sized(queue: &[Value]) -> Answer<()> {
    if queue.len() > MAX_TRACKS || serde_json::to_vec(queue).map_err(|_| INVALID)?.len() > MAX_BYTES
    {
        return Err("JAM_QUEUE_LIMIT");
    }
    Ok(())
}
fn list(m: &Value, origin: &str) -> Answer<(Vec<Value>, usize)> {
    let raw = m["queue"]
        .as_array()
        .filter(|v| v.len() <= MAX_TRACKS)
        .ok_or(INVALID)?;
    let index = m["index"].as_u64().unwrap_or(0) as usize;
    if index >= raw.len().max(1) {
        return Err(INVALID);
    }
    let mut tracks = Vec::with_capacity(raw.len());
    for v in raw {
        tracks.push(normalized(v, origin)?)
    }
    sized(&tracks)?;
    Ok((tracks, index))
}
fn generate() -> String {
    Uuid::new_v4().simple().to_string()[..12].to_ascii_uppercase()
}
fn ended(p: &Peer, reason: &str) {
    p.out
        .json(json!({"type":"jam","event":"left","reason":reason}))
}
impl Room {
    fn move_proof(&self, id: &str) -> String {
        crate::auth::digest(&format!("jam.route.v1:{}:{id}", self.reconnect))
    }
    fn value_at(&self, now: i64) -> f64 {
        let elapsed = if self.playing {
            (now - self.anchor).max(0) as f64 / 1000.0
        } else {
            0.0
        };
        let duration = self
            .queue
            .get(self.index)
            .and_then(|v| seconds(&v["duration"]))
            .unwrap_or(0.);
        (self.position + elapsed).min(if duration > 0.0 { duration } else { 86400.0 })
    }
    fn align(&mut self, position: f64, playing: bool, now: i64) {
        self.position = position;
        self.playing = playing && !self.queue.is_empty() && self.offline_until.is_none();
        self.anchor = now + if self.playing { 350 } else { 0 };
        self.epoch += 1;
    }
    fn accessible(&self, peers: &Peers, items: &[Value]) -> bool {
        self.members
            .iter()
            .all(|member| peers.get(member).is_some_and(|p| allowed(p, items)))
    }
    fn send(&self, id: &str, peers: &Peers, now: i64, full: bool) {
        let Some(p) = peers.get(id) else { return };
        let members = self
            .members
            .iter()
            .filter_map(|member| peers.get(member))
            .map(|p| json!({"id":p.id,"username":p.username,"device":p.name}))
            .collect::<Vec<_>>();
        let mut v = json!({"type":"jam","event":"room","roomId":self.id,"self":id,"members":members,
            "host":self.host,"speaker":self.speaker,"owner":self.owner==p.user&&self.host==id,
            "mode":if self.together{"together"}else{"speaker"},"openControls":self.open_controls,
            "index":self.index,"position":self.value_at(now),"startAt":self.anchor.max(now),
            "playing":self.playing,"serverTime":now,"revision":self.revision,"playlist":self.playlist,
            "epoch":self.epoch,"repeat":self.repeat,"shuffle":self.shuffle,"reconnecting":self.offline_until.is_some()});
        if full {
            v["queue"] = json!(self.queue)
        }
        v["moveProof"] = json!(self.move_proof(id));
        if self.host == id {
            v["code"] = json!(self.code);
            v["reconnect"] = json!(self.reconnect);
        }
        p.out.json(v);
    }
    fn announce(&mut self, peers: &Peers, now: i64, full: bool) {
        self.revision += 1;
        if full {
            self.playlist += 1
        }
        for id in &self.members {
            self.send(id, peers, now, full)
        }
    }
    fn remove(&mut self, id: &str, peers: &Peers, now: i64) {
        self.members.retain(|v| v != id);
        self.rate.remove(id);
        if self.speaker == id || self.host == id {
            self.speaker = self.host.clone();
            self.align(self.value_at(now), false, now);
        }
        self.announce(peers, now, false);
    }
    fn advance(&mut self, now: i64, automatic: bool) {
        let next = if automatic && self.repeat == "one" {
            self.index
        } else {
            self.index + 1
        };
        if next < self.queue.len() {
            self.index = next;
            self.align(0., true, now)
        } else if self.repeat == "all" {
            self.index = 0;
            self.align(0., true, now)
        } else {
            self.align(0., false, now)
        }
    }
    fn control(
        &mut self,
        peer: &Peer,
        peers: &Peers,
        m: &Value,
        origin: &str,
        now: i64,
    ) -> Answer<()> {
        let id = &peer.id;
        let host = self.host == *id;
        let action = m["action"].as_str().ok_or(INVALID)?;
        let controls = host || self.open_controls;
        let rate = self.rate.entry(id.clone()).or_insert((now, 0));
        if now - rate.0 >= 1000 {
            *rate = (now, 0)
        }
        if rate.1 >= 18 {
            return Err(BUSY);
        }
        rate.1 += 1;
        if action == "sync" {
            self.send(id, peers, now, true);
            return Ok(());
        }
        if self.offline_until.is_some() {
            return Err("JAM_HOST_OFFLINE");
        }
        if !host && matches!(action, "options" | "kick" | "rotate" | "host") {
            return Err(DENIED);
        }
        if action == "ended" {
            if *id != self.speaker {
                return Err(DENIED);
            }
            if m["epoch"] != self.epoch || !self.playing {
                return Ok(());
            }
        } else if !controls && !matches!(action, "append" | "nextUp") {
            return Err(DENIED);
        }
        if matches!(action, "remove" | "jump" | "move" | "clear" | "shuffle")
            && m["playlist"] != self.playlist
        {
            return Err(CHANGED);
        }
        if matches!(
            action,
            "play"
                | "pause"
                | "previous"
                | "next"
                | "seek"
                | "jump"
                | "remove"
                | "move"
                | "clear"
                | "shuffle"
                | "repeat"
        ) && self.queue.is_empty()
        {
            return Err(INVALID);
        }
        if matches!(
            action,
            "play" | "pause" | "previous" | "next" | "seek" | "jump"
        ) && m["epoch"] != self.epoch
        {
            return Err(CHANGED);
        }
        let target = || {
            m["target"]
                .as_str()
                .filter(|s| self.members.iter().any(|id| id == s))
                .map(str::to_owned)
                .ok_or(INVALID)
        };
        let cursor = |key: &str| {
            m[key]
                .as_u64()
                .map(|n| n as usize)
                .filter(|n| *n < self.queue.len())
                .ok_or(INVALID)
        };
        let mut full = false;
        match action {
            "options" => {
                let together = mode(&m["mode"])?;
                let open = m["openControls"].as_bool().ok_or(INVALID)?;
                let speaker = target()?;
                if self.speaker != speaker || self.together != together {
                    self.align(self.value_at(now), self.playing, now);
                }
                self.speaker = speaker;
                self.together = together;
                self.open_controls = open;
            }
            "kick" => {
                let target = target()?;
                if target == *id {
                    return Err(DENIED);
                }
                let guest = peers.get(&target).ok_or(INVALID)?;
                if self.banned.len() >= 128 {
                    return Err(BUSY);
                }
                self.banned.insert(guest.user.clone());
                ended(guest, "removed");
                self.remove(&target, peers, now);
                return Ok(());
            }
            "host" => {
                let target = target()?;
                self.host = target.clone();
                self.owner = peers.get(&target).ok_or(INVALID)?.user.clone();
                self.reconnect = Uuid::new_v4().to_string();
                self.code = generate();
            }
            "rotate" => self.code = generate(),
            "play" => self.align(self.value_at(now), true, now),
            "pause" => self.align(self.value_at(now), false, now),
            "seek" => {
                let at = seconds(&m["position"]).ok_or(INVALID)?;
                let duration = seconds(&self.queue[self.index]["duration"]).unwrap_or(0.);
                if duration > 0. && at > duration {
                    return Err(INVALID);
                }
                self.align(at, self.playing, now)
            }
            "previous" => {
                if self.value_at(now) < 3.0 {
                    self.index = self.index.saturating_sub(1)
                }
                self.align(0., true, now)
            }
            "next" | "ended" => self.advance(now, action == "ended"),
            "append" | "nextUp" => {
                let item = normalized(&m["track"], origin)?;
                if !self.accessible(peers, std::slice::from_ref(&item)) {
                    return Err("JAM_SOURCE");
                }
                let at = if action == "nextUp" && controls && !self.queue.is_empty() {
                    self.index + 1
                } else {
                    self.queue.len()
                };
                self.queue.insert(at, item);
                if let Err(e) = sized(&self.queue) {
                    self.queue.remove(at);
                    return Err(e);
                }
                full = true;
            }
            "replace" => {
                let (tracks, index) = list(m, origin)?;
                if tracks.is_empty() {
                    return Err(INVALID);
                }
                if !self.accessible(peers, &tracks) {
                    return Err("JAM_SOURCE");
                }
                self.queue = tracks;
                self.index = index;
                self.shuffle = m["shuffle"] == true;
                if self.shuffle {
                    self.shuffle_upcoming()
                }
                self.align(0., true, now);
                full = true;
            }
            "jump" => {
                self.index = cursor("from")?;
                self.align(0., true, now);
            }
            "remove" => {
                let from = cursor("from")?;
                if from <= self.index {
                    return Err(INVALID);
                }
                self.queue.remove(from);
                full = true;
            }
            "move" => {
                let (from, to) = (cursor("from")?, cursor("to")?);
                if from <= self.index || to <= self.index {
                    return Err(INVALID);
                }
                let item = self.queue.remove(from);
                self.queue.insert(to, item);
                full = true;
            }
            "clear" => {
                self.queue.truncate(self.index + 1);
                full = true;
            }
            "shuffle" => {
                self.shuffle = !self.shuffle;
                if self.shuffle {
                    self.shuffle_upcoming()
                }
                full = true;
            }
            "repeat" => {
                self.repeat = match self.repeat {
                    "off" => "all",
                    "all" => "one",
                    _ => "off",
                };
            }
            _ => return Err(INVALID),
        }
        self.announce(peers, now, full);
        Ok(())
    }
    fn shuffle_upcoming(&mut self) {
        if let Some(rest) = self.queue.get_mut(self.index + 1..) {
            rest.shuffle(&mut rand::thread_rng())
        }
    }
}

impl Rooms {
    pub(super) fn stop_member(&mut self, id: &str, peers: &Peers, now: i64) {
        if let Some(key) = self.find(id)
            && let Some(room) = self.rooms.get_mut(&key)
        {
            if room.host == id {
                self.close(&key, peers, "ended")
            } else {
                if let Some(p) = peers.get(id) {
                    ended(p, "removed")
                }
                room.remove(id, peers, now);
            }
        }
    }
    fn find(&self, id: &str) -> Option<String> {
        self.rooms
            .values()
            .find(|r| r.members.iter().any(|k| k == id))
            .map(|r| r.id.clone())
    }
    fn close(&mut self, room: &str, peers: &Peers, reason: &str) {
        if let Some(r) = self.rooms.remove(room) {
            for id in &r.members {
                if let Some(p) = peers.get(id) {
                    ended(p, reason)
                }
            }
        }
    }
    pub(super) fn sweep(&mut self, peers: &Peers, now: i64) {
        self.attempts.retain(|_, (start, _)| now - *start < 60_000);
        let expired = self
            .rooms
            .iter()
            .filter(|(_, r)| r.expires <= now || r.offline_until.is_some_and(|at| at <= now))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in expired {
            self.close(&id, peers, "expired")
        }
    }
    pub(super) fn disconnect(&mut self, id: &str, peers: &Peers, now: i64) {
        if let Some(key) = self.find(id)
            && let Some(room) = self.rooms.get_mut(&key)
        {
            if room.host == id {
                room.offline_until = Some(now + GRACE);
            }
            room.remove(id, peers, now);
        }
    }
    // Called only while replacing a live socket for the same account and
    // device key. The proof is private to the old socket and changes on use.
    pub(super) fn move_peer(&mut self, old: &str, next: &Peer, proof: &Value, now: i64) -> bool {
        let Some(key) = self.find(old) else {
            return false;
        };
        let Some(room) = self.rooms.get_mut(&key) else {
            return false;
        };
        if room.expires <= now
            || room.offline_until.is_some()
            || !allowed(next, &room.queue)
            || proof != &room.move_proof(old)
            || room.banned.contains(&next.user)
        {
            return false;
        }
        let Some(index) = room.members.iter().position(|v| v == old) else {
            return false;
        };
        room.members[index] = next.id.clone();
        if room.host == old {
            room.host = next.id.clone();
            room.reconnect = Uuid::new_v4().to_string();
        }
        if room.speaker == old {
            room.speaker = next.id.clone()
        }
        if let Some(rate) = room.rate.remove(old) {
            room.rate.insert(next.id.clone(), rate);
        }
        true
    }
    pub(super) fn moved(&mut self, id: &str, peers: &Peers, now: i64) {
        if let Some(key) = self.find(id)
            && let Some(room) = self.rooms.get_mut(&key)
        {
            room.revision += 1;
            for member in &room.members {
                room.send(member, peers, now, member == id)
            }
        }
    }
    pub(super) fn dispatch(
        &mut self,
        id: &str,
        m: &Value,
        peers: &Peers,
        outputs: &Outputs,
        origin: &str,
        now: i64,
    ) {
        let Some(peer) = peers.get(id) else { return };
        if let Err(code) = self.handle(peer, m, peers, outputs, origin, now) {
            peer.out
                .json(json!({"type":"jam","event":"error","error":code}))
        }
    }
    fn handle(
        &mut self,
        peer: &Peer,
        m: &Value,
        peers: &Peers,
        outputs: &Outputs,
        origin: &str,
        now: i64,
    ) -> Answer<()> {
        let id = &peer.id;
        let action = m["action"].as_str().ok_or(INVALID)?;
        if !peer.access.connect {
            return Err(DENIED);
        }
        if action == "clock" {
            if let Some(t) = m["sent"].as_u64() {
                peer.out
                    .json(json!({"type":"jam","event":"clock","serverTime":now,"sent":t}))
            }
            return Ok(());
        }
        let current = self.find(id);
        if matches!(action, "create" | "join" | "rejoin") {
            if current.is_some() {
                return Err("JAM_ALREADY_JOINED");
            }
            if outputs.focus(&peer.user).is_some_and(|active| active != id) {
                return Err("JAM_OTHER_OUTPUT");
            }
            if outputs.mode(&peer.user) == "single"
                && self.rooms.values().any(|r| {
                    r.members
                        .iter()
                        .any(|i| peers.get(i).is_some_and(|other| other.user == peer.user))
                })
            {
                return Err("JAM_ALREADY_JOINED");
            }
            if action == "create" {
                if self.rooms.len() >= MAX_ROOMS
                    || self.rooms.values().any(|r| r.owner == peer.user)
                {
                    return Err(BUSY);
                }
                let (queue, index) = list(m, origin)?;
                if !allowed(peer, &queue) {
                    return Err("JAM_SOURCE");
                }
                let mut code = generate();
                while self.rooms.values().any(|r| r.code == code) {
                    code = generate()
                }
                let mut room = Room {
                    id: Uuid::new_v4().to_string(),
                    code,
                    host: id.clone(),
                    speaker: id.clone(),
                    owner: peer.user.clone(),
                    reconnect: Uuid::new_v4().to_string(),
                    offline_until: None,
                    together: mode(&m["mode"])?,
                    open_controls: m["openControls"] == true,
                    members: vec![id.clone()],
                    banned: HashSet::new(),
                    playing: !queue.is_empty() && m["playing"] == true,
                    position: seconds(&m["position"]).unwrap_or(0.0),
                    anchor: now,
                    queue,
                    index,
                    epoch: 1,
                    playlist: 0,
                    revision: 0,
                    shuffle: m["shuffle"] == true,
                    repeat: parse_repeat(&m["repeat"])?,
                    expires: now + LIFETIME,
                    rate: HashMap::new(),
                };
                room.announce(peers, now, true);
                self.rooms.insert(room.id.clone(), room);
                return Ok(());
            }
            if self.attempts.len() >= 4096 && !self.attempts.contains_key(&peer.user) {
                return Err(BUSY);
            }
            let attempt = self.attempts.entry(peer.user.clone()).or_insert((now, 0));
            if now - attempt.0 >= 60000 {
                *attempt = (now, 0)
            }
            if attempt.1 >= 10 {
                return Err("JAM_TRY_LATER");
            }
            attempt.1 += 1;
            let rejoin = action == "rejoin";
            let code = m["code"]
                .as_str()
                .filter(|c| c.len() == 12 && c.bytes().all(|b| b.is_ascii_hexdigit()))
                .unwrap_or("");
            let r = self
                .rooms
                .values_mut()
                .find(|r| {
                    if rejoin {
                        r.offline_until.is_some_and(|at| at > now)
                            && r.owner == peer.user
                            && r.id == m["roomId"]
                            && r.reconnect == m["reconnect"]
                    } else {
                        r.code.eq_ignore_ascii_case(code) && r.offline_until.is_none()
                    }
                })
                .ok_or(GONE)?;
            if r.expires <= now || r.banned.contains(&peer.user) {
                return Err(GONE);
            }
            if r.members.len() >= MEMBERS {
                return Err(BUSY);
            }
            if !allowed(peer, &r.queue) {
                return Err("JAM_SOURCE");
            }
            if rejoin {
                r.host = id.clone();
                r.speaker = id.clone();
                r.reconnect = Uuid::new_v4().to_string();
                r.offline_until = None;
            }
            r.members.push(id.clone());
            self.attempts.remove(&peer.user);
            r.revision += 1;
            for member in &r.members {
                r.send(member, peers, now, member == id)
            }
            return Ok(());
        }
        let key = current.ok_or(GONE)?;
        if key != m["roomId"] {
            return Err(GONE);
        }
        let room = self.rooms.get_mut(&key).ok_or(GONE)?;
        if room.expires <= now {
            return Err(GONE);
        }
        if action == "leave" || action == "end" {
            if room.host == *id {
                self.close(&key, peers, "ended")
            } else if action == "end" {
                return Err(DENIED);
            } else {
                ended(peer, "left");
                room.remove(id, peers, now)
            }
            return Ok(());
        }
        room.control(peer, peers, m, origin, now)
    }
}
