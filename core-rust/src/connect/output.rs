//! One coordinator per music node. Its lock serializes output allocation
//! across local HTTP, the direct TLS listener, the gateway and Connect.
mod listen;
mod resume;
use super::{Connect, Hub, Peer, STALE_MS};
use crate::{
    auth::{self, User},
    db::{one, rows, transaction},
    error::{ApiError, Result},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default, Copy, Clone, PartialEq, Eq)]
enum Mode {
    #[default]
    Single,
    Multiple,
}
impl Mode {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "single" => Ok(Self::Single),
            "multiple" => Ok(Self::Multiple),
            _ => Err(ApiError::invalid("Expected single or multiple.")),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Multiple => "multiple",
        }
    }
}

#[derive(Default)]
struct Rules {
    default: Mode,
    users: HashMap<String, Mode>,
}
impl Rules {
    fn load(c: &Connection) -> Result<Self> {
        let mut policy = Self::default();
        if let Some(row) = one(
            c,
            "SELECT value FROM metadata WHERE key='playback_mode'",
            [],
        )? {
            policy.default = Mode::parse(row["value"].as_str().unwrap_or_default())?;
        }
        for item in rows(c, "SELECT user_id,mode FROM playback_overrides", [])? {
            let id = item["user_id"].as_str().ok_or_else(ApiError::missing)?;
            policy.users.insert(
                id.to_owned(),
                Mode::parse(item["mode"].as_str().unwrap_or_default())?,
            );
        }
        Ok(policy)
    }
    fn mode(&self, user: &str) -> Mode {
        self.users.get(user).copied().unwrap_or(self.default)
    }
}

pub(crate) struct StreamPermit(Arc<AtomicBool>);
impl StreamPermit {
    pub fn active(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
struct Output {
    session: String,
    turn: String,
    // Unlike the public conflict turn, this proof is returned only to the
    // player which claimed the output. It never appears in URLs or events.
    move_proof: String,
    track: String,
    peer: Option<String>,
    touched: i64,
    playing: bool,
    managed: bool,
    saved: Option<resume::Checkpoint>,
    listen: Option<listen::Listen>,
    // The final HTTP release can arrive just after the WebSocket closes.
    // Dropping this sender wakes all listeners waiting for that release.
    closing: Option<(tokio::time::Instant, tokio::sync::watch::Sender<()>)>,
    live: Arc<AtomicBool>,
    // Optional bounded, long-poll notification for listeners who cannot
    // use Connect. Dropping this sender wakes only this output's owner.
    watcher: Option<tokio::sync::watch::Sender<()>>,
}
impl Drop for Output {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}
#[derive(Default)]
pub(super) struct Outputs {
    rules: Rules,
    // At most one map entry per user in single-output mode.
    seats: HashMap<String, HashMap<String, Output>>,
}
fn device(value: &str) -> Result<&str> {
    if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::invalid("Invalid playback device."));
    }
    Ok(value)
}
fn key(session: &str, device: &str) -> String {
    auth::digest(&format!("{session}:{device}"))
}
impl Peer {
    fn output_key(&self) -> String {
        key(
            &self.digest,
            if self.capabilities.contains(&"output") {
                &self.device_key
            } else {
                ""
            },
        )
    }
}
fn busy(output: &Output) -> ApiError {
    ApiError::conflict(
        "PLAYBACK_IN_USE",
        json!({"turn":output.turn,"playbackMode":"single"}),
    )
}
impl Outputs {
    pub(super) fn prune(&mut self, now: i64) {
        self.seats.retain(|_, seats| {
            seats.retain(|_, s| {
                (now - s.touched < STALE_MS && (s.managed || s.peer.is_some()))
                    || Arc::strong_count(&s.live) > 1
            });
            !seats.is_empty()
        });
    }
    pub(super) fn has_seats(&self) -> bool {
        !self.seats.is_empty()
    }
    pub(super) fn sessions(&self) -> impl Iterator<Item = String> + '_ {
        self.seats
            .values()
            .flat_map(|m| m.values().map(|s| s.session.clone()))
    }
    pub(super) fn retain_valid(&mut self, valid: &HashMap<String, String>) {
        self.seats.retain(|_, m| {
            m.retain(|_, s| valid.contains_key(&s.session));
            !m.is_empty()
        });
    }
    pub(super) fn mode(&self, user: &str) -> &'static str {
        self.rules.mode(user).name()
    }
    pub(super) fn focus(&self, user: &str) -> Option<&str> {
        if self.rules.mode(user) == Mode::Multiple {
            return None;
        }
        self.seats.get(user)?.values().next()?.peer.as_deref()
    }
    pub(super) fn leave(&mut self, user: &str, peer: &str) {
        if let Some(seats) = self.seats.get_mut(user) {
            seats.retain(|_, s| s.peer.as_deref() != Some(peer))
        }
    }
    pub(super) fn disconnected(&mut self, user: &str, peer: &str) {
        if let Some(seats) = self.seats.get_mut(user) {
            seats.retain(|_, seat| {
                if seat.peer.as_deref() != Some(peer) {
                    return true;
                }
                seat.peer = None;
                if seat.managed {
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
                    seat.closing = Some((deadline, tokio::sync::watch::Sender::new(())));
                }
                // Keep the bounded HTTP output during a brief socket
                // reconnect. It cannot be renewed by a different session.
                seat.managed || Arc::strong_count(&seat.live) > 1
            });
        }
    }
    pub(super) fn reset(&mut self) {
        self.seats.clear()
    }
    fn reserve(
        &mut self,
        user: &str,
        session: &str,
        output: &str,
        track: &str,
        now: i64,
        managed: bool,
    ) -> Result<&mut Output> {
        let multiple = self.rules.mode(user) == Mode::Multiple;
        if self.seats.len() >= 1024 && !self.seats.contains_key(user) {
            return Err(ApiError::limit());
        }
        let seats = self.seats.entry(user.to_owned()).or_default();
        if !multiple && let Some(s) = seats.iter().find(|(k, _)| *k != output) {
            return Err(busy(s.1));
        }
        if seats.len() >= 16 && !seats.contains_key(output) {
            return Err(ApiError::limit());
        }
        let slot = seats.entry(output.to_owned()).or_insert_with(|| Output {
            session: session.to_owned(),
            turn: uuid::Uuid::new_v4().to_string(),
            move_proof: String::new(),
            track: track.to_owned(),
            peer: None,
            touched: now,
            playing: true,
            managed,
            saved: None,
            listen: None,
            closing: None,
            live: Arc::new(AtomicBool::new(true)),
            watcher: None,
        });
        if slot.track != track {
            // Native gapless players read the tail and preload the next song
            // under the same authenticated output. Keep both reads attached
            // to its revocation flag. Moving the output still closes both.
            if managed || slot.managed {
                slot.live.store(false, Ordering::Release);
                slot.live = Arc::new(AtomicBool::new(true));
            }
            slot.track = track.to_owned();
        }
        slot.touched = now;
        slot.closing = None;
        slot.managed |= managed;
        Ok(slot)
    }
    fn move_route(
        &mut self,
        user: &str,
        session: &str,
        device: &str,
        b: &Value,
        now: i64,
    ) -> Result<(String, String)> {
        let expired = || ApiError::new(409, "OUTPUT_EXPIRED");
        let seats = self.seats.get_mut(user).ok_or_else(expired)?;
        let proof = b["moveProof"]
            .as_str()
            .filter(|s| s.len() == 36)
            .ok_or_else(expired)?;
        let next = key(session, device);
        let previous = seats
            .iter()
            .find(|(k, s)| {
                s.managed
                    && s.track == b["trackId"]
                    && s.move_proof == proof
                    && **k == key(&s.session, device)
            })
            .map(|(k, _)| k.clone())
            .ok_or_else(expired)?;
        // A retry after a lost response may only recover the current turn
        // in the destination session, never move the output backwards.
        if previous == next {
            return Ok((seats[&next].turn.clone(), previous));
        }
        if seats.contains_key(&next) || seats[&previous].turn != b["turn"] {
            return Err(expired());
        }
        let mut seat = seats.remove(&previous).ok_or_else(expired)?;
        seat.live.store(false, Ordering::Release);
        seat.live = Arc::new(AtomicBool::new(true));
        seat.session = session.to_owned();
        seat.peer = None;
        seat.closing = None;
        seat.watcher = None;
        seat.touched = now;
        seat.turn = uuid::Uuid::new_v4().to_string();
        let turn = seat.turn.clone();
        seats.insert(next, seat);
        Ok((turn, previous))
    }

    pub(super) fn state(&mut self, p: &Peer, s: &Value, now: i64) -> Result<()> {
        let playing = s["playing"] == true;
        let output = p.output_key();
        if let Some(seat) = self.seats.get_mut(&p.user).and_then(|m| m.get_mut(&output)) {
            if seat.peer.as_deref().is_some_and(|id| id != p.id)
                && self.rules.mode(&p.user) == Mode::Single
            {
                return if playing { Err(busy(seat)) } else { Ok(()) };
            }
            // An old "playing" event must not overwrite a newer track claim.
            if seat.track != s["track"]["id"] && p.capabilities.contains(&"output") {
                return Ok(());
            }
            seat.peer = Some(p.id.clone());
            seat.closing = None;
            seat.touched = now;
            seat.playing = playing;
            return Ok(());
        }
        if !playing {
            return Ok(());
        }
        if p.capabilities.contains(&"output") {
            return Err(ApiError::new(409, "OUTPUT_EXPIRED"));
        }
        let seat = self.reserve(
            &p.user,
            &p.digest,
            &output,
            s["track"]["id"].as_str().unwrap_or(""),
            now,
            false,
        )?;
        seat.peer = Some(p.id.clone());
        Ok(())
    }
}

impl Hub {
    pub(super) fn silence(&mut self, peer: &str, now: i64) {
        let Some(p) = self.peers.get_mut(peer) else {
            return;
        };
        if let Some(state) = p.state.as_mut() {
            state["playing"] = json!(false);
            state["buffering"] = json!(false);
            p.sequence += 1;
            state["sequence"] = json!(p.sequence);
            if !p.capabilities.contains(&"output") {
                p.out.json(
                    json!({"type":"command","id":uuid::Uuid::new_v4().to_string(),
                    "action":"pause","expiresAt":now+super::COMMAND_MS,"trackId":state["track"]["id"]}),
                );
            }
        }
        if p.capabilities.contains(&"output") {
            p.out.json(json!({"type":"playbackLost"}));
        }
    }
    fn reconcile(&mut self, now: i64) {
        self.outputs.prune(now);
        let mut removed = Vec::new();
        for (user, seats) in &mut self.outputs.seats {
            if self.outputs.rules.mode(user) == Mode::Multiple || seats.len() < 2 {
                continue;
            }
            let Some(chosen) = seats
                .iter()
                .max_by_key(|(k, s)| (s.playing, s.touched, *k))
                .map(|(k, _)| k.clone())
            else {
                continue;
            };
            seats.retain(|k, s| {
                if *k == chosen {
                    return true;
                }
                if let Some(id) = &s.peer {
                    removed.push(id.clone())
                }
                false
            });
        }
        for peer in removed {
            self.silence(&peer, now)
        }
        self.reports.retain(|_, r| {
            self.outputs.rules.mode(&r.user) == Mode::Multiple
                || r.data["playing"] != true
                || self
                    .outputs
                    .seats
                    .get(&r.user)
                    .is_some_and(|seats| seats.contains_key(&r.output))
        });
        let users = self
            .peers
            .values()
            .map(|p| p.user.clone())
            .collect::<HashSet<_>>();
        for user in users {
            self.broadcast(&user, now);
        }
    }
}

impl Connect {
    /// Stop one live output, never a user's other devices. The paired owner
    /// or local admin was checked by the HTTP handler. Match the timestamp as
    /// well so an old dashboard cannot terminate a replacement connection.
    pub async fn stop_playback(&self, id: &str, connected: i64, reason: &str) -> Result<String> {
        let now = (self.options.now)();
        let mut guard = self.inner.lock().await;
        let hub = &mut *guard;
        let (uid, username) = if let Some(peer) = hub
            .peers
            .get(id)
            .filter(|p| p.opened_at == connected && p.live(now))
        {
            let uid = peer.user.clone();
            let username = peer.username.clone();
            peer.out
                .json(json!({"type":"sessionStopped","reason":reason}));
            hub.jams.stop_member(id, &hub.peers, now);
            hub.silence(id, now);
            hub.outputs.leave(&uid, id);
            (uid, username)
        } else {
            let (key, report) = hub
                .reports
                .iter()
                .find(|(_, r)| r.data["id"] == id && r.data["connectedAt"] == connected)
                .ok_or_else(ApiError::missing)?;
            let uid = report.user.clone();
            let username = report.data["username"].as_str().unwrap_or("").to_owned();
            let key = key.clone();
            if let Some(seats) = hub.outputs.seats.get_mut(&uid) {
                seats.remove(&report.output);
            }
            hub.reports.remove(&key);
            (uid, username)
        };
        hub.broadcast(&uid, now);
        Ok(username)
    }
    pub async fn release_session(&self, session: &str) {
        let mut hub = self.inner.lock().await;
        hub.outputs.seats.retain(|_, seats| {
            seats.retain(|_, s| s.session != session);
            !seats.is_empty()
        });
        hub.reports.retain(|_, r| r.digest != session);
        for p in hub.peers.values().filter(|p| p.digest == session) {
            p.out.stop(super::Closing::Close(4001, "Session expired"));
        }
    }
    pub async fn load_rules(&self) -> Result<()> {
        self.inner.lock().await.outputs.rules = self.store.call(|c| Rules::load(c)).await?;
        Ok(())
    }
    pub async fn playback_mode(&self, user: &str) -> &'static str {
        self.inner.lock().await.outputs.mode(user)
    }
    pub async fn policy(&self, remote: bool, change: Option<Value>) -> Result<Value> {
        let mut hub = self.inner.lock().await;
        let editing = change.is_some();
        let (rules,reply)=self.store.call(move|c|transaction(c,|c|{
            if let Some(b)=change {
                let mode=b["mode"].as_str().ok_or_else(||ApiError::invalid("Missing playback mode."))?;
                let member=b.get("memberId");
                let local=b.get("userId");
                match (member,local){
                    (None,None) if b["scope"]=="server"=>{
                        Mode::parse(mode)?;
                        c.execute("INSERT INTO metadata VALUES('playback_mode',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[mode])?;
                    }
                    (Some(_),None)|(None,Some(_)) if b["scope"]=="user"=>{
                        let row=if let Some(id)=member{
                            one(c,"SELECT e.user_id AS id FROM local_grants g JOIN instance_link l ON l.state='active'
                                JOIN external_identities e ON e.issuer=l.issuer AND e.subject=g.subject
                                WHERE g.id=? AND g.state!='revoked'",[id.as_str().ok_or_else(ApiError::missing)?])?
                        }else if !remote{
                            one(c,"SELECT id FROM users WHERE id=? AND NOT EXISTS
                              (SELECT 1 FROM external_identities e WHERE e.user_id=users.id AND e.managed=1)",
                              [b["userId"].as_str().ok_or_else(ApiError::missing)?])?
                        }else{return Err(ApiError::new(403,"LOCAL_ADMIN_REQUIRED"))};
                        let row=row.ok_or_else(ApiError::missing)?;
                        let user=row["id"].as_str().ok_or_else(ApiError::missing)?;
                        if mode=="inherit"{
                            c.execute("DELETE FROM playback_overrides WHERE user_id=?",[user])?;
                        }else{
                            Mode::parse(mode)?;
                            c.execute("INSERT INTO playback_overrides VALUES(?,?) ON CONFLICT(user_id) DO UPDATE SET mode=excluded.mode",params![user,mode])?;
                        }
                    }
                    _=>return Err(ApiError::invalid("Choose either a server or a single account.")),
                }
            }
            let rules=Rules::load(c)?;
            if editing {
                // Independent playback must never inherit an old shared queue
                // when the administrator later switches back to Connect.
                c.execute("DELETE FROM playback_resume WHERE COALESCE(
                    (SELECT mode FROM playback_overrides WHERE user_id=playback_resume.user_id),
                    ?)='multiple'", [rules.default.name()])?;
            }
            let members=rows(c,"SELECT g.id AS memberId,g.username,g.role,COALESCE(p.mode,'inherit') AS mode
                FROM local_grants g JOIN instance_link l ON l.state='active'
                JOIN external_identities e ON e.issuer=l.issuer AND e.subject=g.subject
                LEFT JOIN playback_overrides p ON p.user_id=e.user_id
                WHERE g.state!='revoked' ORDER BY g.role DESC,g.username COLLATE NOCASE",[])?;
            let mut answer=json!({"defaultMode":rules.default.name(),"members":members});
            if !remote{
                answer["users"]=json!(rows(c,"SELECT u.id AS userId,u.username,u.role,COALESCE(p.mode,'inherit') AS mode
                    FROM users u LEFT JOIN playback_overrides p ON p.user_id=u.id
                    WHERE NOT EXISTS (SELECT 1 FROM external_identities e WHERE e.user_id=u.id)
                    ORDER BY u.username COLLATE NOCASE",[])?);
            }
            Ok((rules,answer))
        })).await?;
        if editing {
            hub.outputs.rules = rules;
            hub.outputs.forget_independent();
            hub.reconcile((self.options.now)());
        }
        Ok(reply)
    }

    pub async fn output(&self, user: &User, session: String, b: Value) -> Result<Value> {
        let device = device(b["deviceId"].as_str().unwrap_or_default())?;
        let key = key(&session, device);
        let action = b["action"].as_str().unwrap_or_default();
        let now = (self.options.now)();
        let mut hub = self.inner.lock().await;
        hub.outputs.prune(now);
        let mode = hub.outputs.mode(&user.id);
        let track = b["trackId"].as_str().unwrap_or_default();
        if action == "release" {
            if let Some(seats) = hub.outputs.seats.get_mut(&user.id)
                && seats
                    .get(&key)
                    .is_some_and(|s| s.track == track && s.turn == b["turn"])
            {
                if let Some(mut seat) = seats.remove(&key) {
                    seat.finish_listen(&self.store, &b, now).await;
                    if mode == "single" {
                        seat.progress(&self.store, &user.id, &b, now).await;
                    }
                }
                hub.broadcast(&user.id, now);
            }
            return Ok(json!({"playbackMode":mode}));
        }
        user.access.check(track)?;
        if action == "move" {
            let (turn, previous) = hub
                .outputs
                .move_route(&user.id, &session, device, &b, now)?;
            hub.reports.retain(|_, r| r.output != previous);
            hub.broadcast(&user.id, now);
            return Ok(json!({"playbackMode":mode,"turn":turn}));
        }
        if !matches!(action, "claim" | "take" | "pulse") {
            return Err(ApiError::invalid("Invalid playback operation."));
        }
        if action == "pulse" {
            let seat = hub
                .outputs
                .seats
                .get_mut(&user.id)
                .and_then(|s| s.get_mut(&key))
                .filter(|s| s.track == track && s.turn == b["turn"])
                .ok_or_else(|| ApiError::new(409, "OUTPUT_EXPIRED"))?;
            seat.touched = now;
            if mode == "single" && seat.peer.is_none() {
                seat.progress(&self.store, &user.id, &b, now).await;
                seat.closing = None;
            }
            let turn = seat.turn.clone();
            if b["wait"] == true {
                if seat
                    .watcher
                    .as_ref()
                    .is_some_and(|s| s.receiver_count() > 0)
                {
                    return Err(ApiError::new(429, "OUTPUT_WATCH_BUSY"));
                }
                let (tx, mut rx) = tokio::sync::watch::channel(());
                seat.watcher = Some(tx);
                drop(hub);
                if tokio::time::timeout(std::time::Duration::from_secs(12), rx.changed())
                    .await
                    .is_ok()
                {
                    return Err(ApiError::new(409, "OUTPUT_EXPIRED"));
                }
            }
            return Ok(json!({"playbackMode":mode,"turn":turn}));
        }
        if action == "take" && mode == "single" {
            let old = hub
                .outputs
                .seats
                .get(&user.id)
                .and_then(|seats| seats.values().next());
            if let Some(old) = old {
                if old.turn != b["turn"] {
                    return Err(busy(old));
                }
                let prior = old.peer.clone();
                if let Some(id) = prior {
                    hub.silence(&id, now)
                }
                hub.outputs.seats.remove(&user.id);
                hub.reports.retain(|_, r| r.user != user.id);
            }
        }
        let peer = hub
            .peers
            .values()
            .find(|p| p.user == user.id && p.player() && p.output_key() == key)
            .map(|p| p.id.clone());
        let slot = hub
            .outputs
            .reserve(&user.id, &session, &key, track, now, true)?;
        slot.peer = peer;
        slot.playing = true;
        slot.watcher = None;
        slot.turn = uuid::Uuid::new_v4().to_string();
        slot.move_proof = uuid::Uuid::new_v4().to_string();
        let reply = json!({"playbackMode":mode,"turn":slot.turn,"moveProof":slot.move_proof});
        hub.broadcast(&user.id, now);
        Ok(reply)
    }
    pub async fn stream_output(
        &self,
        user: &User,
        session: &str,
        device_id: Option<&str>,
        track: &str,
    ) -> Result<StreamPermit> {
        let now = (self.options.now)();
        let mut hub = self.inner.lock().await;
        hub.outputs.prune(now);
        let id = key(session, device_id.map(device).transpose()?.unwrap_or(""));
        if let Some(seats) = hub.outputs.seats.get_mut(&user.id) {
            // A Range request can reuse the same authenticated output. Clients
            // predating output IDs can still seek within their one current track.
            let key = if device_id.is_none() && !seats.contains_key(&id) {
                seats
                    .iter()
                    .find(|(_, s)| s.session == session && s.track == track)
                    .map(|(k, _)| k)
                    .cloned()
                    .unwrap_or(id.clone())
            } else {
                id.clone()
            };
            if let Some(active) = seats.get_mut(&key).filter(|s| s.track == track) {
                active.touched = now;
                return Ok(StreamPermit(active.live.clone()));
            }
        }
        if device_id.is_some() {
            return Err(ApiError::new(409, "OUTPUT_EXPIRED"));
        }
        let slot = hub
            .outputs
            .reserve(&user.id, session, &id, track, now, false)?;
        Ok(StreamPermit(slot.live.clone()))
    }
}

impl Outputs {
    pub(super) fn report(
        &mut self,
        uid: &str,
        session: &str,
        slot: &str,
        s: &Value,
        now: i64,
    ) -> Result<String> {
        self.prune(now);
        let mut output = slot.to_owned();
        if let Some(seats) = self.seats.get_mut(uid) {
            let legacy = key(session, "");
            if !seats.contains_key(slot) && seats.contains_key(&legacy) {
                output = legacy;
            }
            if s["playing"] != true {
                if s.is_null()
                    || (!seats.get(&output).is_some_and(|seat| seat.managed)
                        && s["buffering"] != true)
                {
                    seats.remove(&output);
                }
                return Ok(output);
            }
        }
        if s["playing"] == true {
            self.reserve(
                uid,
                session,
                &output,
                s["track"]["id"].as_str().ok_or_else(ApiError::missing)?,
                now,
                true,
            )?;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preloading_on_one_device_preserves_reads_until_that_device_loses_output() {
        let mut policy = Outputs::default();
        let same = key("first-session", "");
        let reader = StreamPermit(
            policy
                .reserve("user", "first-session", &same, "local:one", 10, false)
                .unwrap()
                .live
                .clone(),
        );
        let next = StreamPermit(
            policy
                .reserve("user", "first-session", &same, "local:two", 20, false)
                .unwrap()
                .live
                .clone(),
        );
        assert!(reader.active() && next.active());
        assert!(
            policy
                .reserve("user", "other-session", "other", "local:other", 21, false)
                .is_err()
        );
        policy.seats.remove("user");
        assert!(!reader.active() && !next.active());
    }
    #[test]
    fn changing_a_keyed_web_output_expires_previous_ranges() {
        let mut policy = Outputs::default();
        let id = key("session", "device");
        let reader = StreamPermit(
            policy
                .reserve("user", "session", &id, "local:one", 10, true)
                .unwrap()
                .live
                .clone(),
        );
        let seat = policy
            .reserve("user", "session", &id, "local:two", 11, true)
            .unwrap();
        assert!(!reader.active());
        assert_eq!(seat.track, "local:two");
    }
}
