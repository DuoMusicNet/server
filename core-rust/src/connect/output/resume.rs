//! A single output is authoritative. Merely opening a player, receiving a
//! remote queue, or loading a paused bookmark cannot replace that output.
use super::{Connect, Hub, Mode, Output, Outputs, User};
use crate::{
    catalog::Access,
    connect::{MAX_MESSAGE, seconds, track},
    db::{Store, one, transaction},
    error::Result,
};
use rusqlite::params;
use serde_json::{Value, json};

pub(super) struct Checkpoint {
    queue_key: String,
    track: String,
    index: usize,
    position: f64,
    playing: bool,
    shuffle: bool,
    repeat: String,
    updated: i64,
}

impl Checkpoint {
    fn changed(&self, last: &Self) -> bool {
        if self.queue_key != last.queue_key
            || self.index != last.index
            || self.track != last.track
            || self.playing != last.playing
            || self.shuffle != last.shuffle
            || self.repeat != last.repeat
        {
            return true;
        }
        let elapsed = (self.updated - last.updated).max(0);
        let moved = self.position - last.position;
        // A seek or pause is significant immediately. Idle heartbeats never
        // write. Allow the normal clock to advance between checkpoints.
        moved.abs() > 0.001
            && (!self.playing || elapsed >= 5000 || (moved - elapsed as f64 / 1000.0).abs() > 1.0)
    }
}

/// Keep only Connect's bounded metadata. Strip the previous route, tokens and
/// arbitrary fields before committing. The next client builds its own URLs.
pub(super) fn portable(t: &Value, public_url: &str) -> Option<Value> {
    let mut item = track(t, public_url).ok()?;
    let cover = item["coverUrl"].as_str().unwrap_or_default();
    if let Some(path) = cover.strip_prefix(public_url) {
        item["coverUrl"] = json!(path);
    }
    for field in ["artistId", "albumId"] {
        if crate::library::reference(item[field].as_str().unwrap_or("")).is_err() {
            item[field] = json!("");
        }
    }
    Some(item)
}

impl Hub {
    pub(in crate::connect) async fn remember(&mut self, store: &Store, id: &str, now: i64) {
        let Some(p) = self.peers.get(id) else { return };
        let Some(state) = p.state.as_ref() else {
            return;
        };
        let Some(seat) = self
            .outputs
            .seats
            .get_mut(&p.user)
            .and_then(|m| m.get_mut(&p.output_key()))
            .filter(|s| {
                s.peer.as_deref() == Some(id) && (!s.managed || s.track == state["track"]["id"])
            })
        else {
            return;
        };
        seat.listen(
            store,
            &p.user,
            state,
            &self.public_url,
            now,
            self.outputs.rules.mode(&p.user) == Mode::Single,
        )
        .await;
        if self.outputs.rules.mode(&p.user) != Mode::Single {
            return;
        }
        // Revisions are scoped to one socket, not to the device or user.
        let queue = p.queue.as_ref().and_then(|q| q["queue"].as_array());
        // A native gapless player may already be reading the next file.
        // Its published selection, not the most recent Range read, is current.
        let revision = state["queueRevision"]
            .as_str()
            .or_else(|| state["track"]["id"].as_str())
            .unwrap_or_default();
        let key = format!("{id}/{revision}");
        seat.save(
            store,
            &p.user,
            state,
            queue.map(Vec::as_slice),
            key,
            &self.public_url,
            now,
        )
        .await;
    }
}

impl Outputs {
    pub(super) fn forget_independent(&mut self) {
        for (uid, seats) in &mut self.seats {
            if self.rules.mode(uid) == Mode::Multiple {
                for seat in seats.values_mut() {
                    seat.saved = None;
                }
            }
        }
    }

    pub(in crate::connect) async fn remember_report(
        &mut self,
        store: &Store,
        uid: &str,
        output: &str,
        session: &str,
        state: &Value,
        now: i64,
    ) {
        let Some(seat) = self
            .seats
            .get_mut(uid)
            .and_then(|m| m.get_mut(output))
            .filter(|s| s.session == session && s.track == state["track"]["id"])
        else {
            return;
        };
        seat.listen(
            store,
            uid,
            state,
            "",
            now,
            self.rules.mode(uid) == Mode::Single,
        )
        .await;
        if self.rules.mode(uid) != Mode::Single {
            return;
        }
        // A non-Connect listener cannot submit a remote queue or control
        // another device. The track is checked against its access in report().
        seat.save(store, uid, state, None, seat.track.clone(), "", now)
            .await;
    }
}

impl Output {
    #[allow(clippy::too_many_arguments)]
    async fn save(
        &mut self,
        store: &Store,
        user: &str,
        state: &Value,
        queue: Option<&[Value]>,
        key: String,
        public_url: &str,
        now: i64,
    ) {
        if state["buffering"] == true {
            return;
        }
        let mut position = seconds(&state["position"]).unwrap_or(0.0);
        if let Some(duration) = seconds(&state["duration"]).filter(|v| *v > 0.) {
            position = position.min(duration);
        }
        let index = if queue.is_some() {
            state["queueIndex"].as_u64().unwrap_or(0) as usize
        } else {
            0
        };
        let point = Checkpoint {
            queue_key: key,
            track: state["track"]["id"].as_str().unwrap_or_default().to_owned(),
            index,
            position,
            playing: state["playing"] == true,
            shuffle: queue.is_some() && state["shuffle"] == true,
            repeat: if queue.is_some() {
                state["repeat"].as_str().unwrap_or("off")
            } else {
                "off"
            }
            .to_owned(),
            updated: now,
        };
        if self.saved.as_ref().is_some_and(|last| !point.changed(last)) {
            return;
        }
        let payload = if self
            .saved
            .as_ref()
            .is_none_or(|last| last.queue_key != point.queue_key)
        {
            let items = queue.unwrap_or_else(|| std::slice::from_ref(&state["track"]));
            let Some(items) = items
                .iter()
                .map(|t| portable(t, public_url))
                .collect::<Option<Vec<_>>>()
            else {
                return;
            };
            let Ok(body) = serde_json::to_string(&items) else {
                return;
            };
            if body.len() > MAX_MESSAGE {
                return;
            }
            Some(body)
        } else {
            None
        };
        let uid = user.to_owned();
        let digest = self.session.clone();
        let result=store.call(move|c| transaction(c,|c|{
            if let Some(payload) = payload {
                let written = c.execute("INSERT INTO playback_resume(user_id,grant_id,queue)
                    SELECT s.user_id,l.grant_id,? FROM sessions s LEFT JOIN linked_sessions l ON l.digest=s.digest
                    WHERE s.user_id=? AND s.digest=? AND s.expires_at>?
                    ON CONFLICT(user_id) DO UPDATE SET grant_id=excluded.grant_id,queue=excluded.queue",
                    params![payload,uid,digest,now])?;
                if written==0{return Ok(None)}
            }
            c.execute("INSERT INTO playback_progress(user_id,track,queue_index,position,shuffle,repeat_mode,updated)
                VALUES (?,?,?,?,?,?,?) ON CONFLICT(user_id) DO UPDATE SET track=excluded.track,
                queue_index=excluded.queue_index,position=excluded.position,shuffle=excluded.shuffle,
                repeat_mode=excluded.repeat_mode,updated=excluded.updated",
                params![uid,point.track,point.index,point.position,point.shuffle,point.repeat,point.updated])?;
            Ok(Some(point))
        })).await;
        match result {
            Ok(point) => self.saved = point,
            Err(e) => {
                // A failed bookmark must not interrupt playback. Retry on
                // the next sample with the complete queue.
                self.saved = None;
                eprintln!("Failed to save playback progress: {}", e.code);
            }
        }
    }

    pub(super) async fn progress(&mut self, store: &Store, user: &str, body: &Value, now: i64) {
        let Some(position) = seconds(&body["position"]) else {
            return;
        };
        let Some(point) = self.saved.as_mut().filter(|s| s.track == self.track) else {
            // HTTP-only playback (e.g. a filtered WebSocket). Never substitute
            // this one-track fallback for an existing ordered Connect queue.
            if body["track"]["id"] == self.track
                && let Ok(t) = track(&body["track"], "")
            {
                let state =
                    json!({"position":position,"duration":t["duration"],"track":t,"playing":true});
                self.save(store, user, &state, None, self.track.clone(), "", now)
                    .await;
            }
            return;
        };
        if (position - point.position).abs() <= 0.001 {
            return;
        }
        if body["action"] == "pulse" && now - point.updated < 4000 {
            return;
        }
        let uid = user.to_owned();
        let track = self.track.clone();
        // The caller verified session, device, track and output turn under
        // the coordinator lock. A delayed pagehide cannot undo a transfer.
        if let Err(e) = store
            .call(move |c| {
                c.execute(
                    "UPDATE playback_progress SET position=?,updated=? WHERE user_id=? AND track=?",
                    params![position, now, uid, track],
                )?;
                Ok(())
            })
            .await
        {
            eprintln!("Failed to finish playback progress: {}", e.code);
        } else {
            point.position = position;
            point.updated = now;
        }
    }
}

fn snapshot(row: Value, access: &Access, enabled: &[String]) -> Option<Value> {
    let queue: Vec<Value> = serde_json::from_str(row["queue"].as_str()?).ok()?;
    let index = row["queue_index"].as_u64()? as usize;
    if queue.get(index)?["id"] != row["track"] || queue.len() > 1000 {
        return None;
    }
    let allowed = |id: &str| {
        crate::library::reference(id)
            .is_ok_and(|source| access.allows(source) && enabled.iter().any(|x| x == source))
    };
    let mut items = Vec::with_capacity(queue.len());
    let mut cursor = None;
    for (i, t) in queue.iter().enumerate() {
        if !allowed(t["id"].as_str()?) {
            continue;
        }
        if i == index {
            cursor = Some(items.len())
        }
        let mut item = portable(t, "")?;
        for field in ["artistId", "albumId"] {
            if !allowed(item[field].as_str()?) {
                item[field] = json!("")
            }
        }
        if let Some(art) = item["coverUrl"]
            .as_str()?
            .strip_prefix("/api/v1/catalog/artwork/")
            && !allowed(&art.replace("%3A", ":"))
        {
            item["coverUrl"] = json!("")
        }
        items.push(item);
    }
    let index = cursor?;
    let duration = seconds(&items[index]["duration"]).unwrap_or_default();
    let mut position = seconds(&row["position"])?;
    if duration > 0. && position >= duration {
        position = 0.
    }
    Some(
        json!({"queue":items,"index":index,"position":position,"repeat":row["repeat_mode"],
        "shuffle":row["shuffle"]==1,"playing":false,"updatedAt":row["updated"]}),
    )
}

impl Connect {
    pub async fn resume(&self, user: &User, session: String, enabled: &[String]) -> Result<Value> {
        let uid = user.id.clone();
        let mut hub = self.inner.lock().await;
        // The socket shutdown and keepalive POST use separate connections.
        // A controller awaiting the final sample must not block the very
        // release it is waiting for. Never extend the deadline on retries.
        if hub.outputs.rules.mode(&uid) == Mode::Single
            && let Some((deadline, closing)) = hub
                .outputs
                .seats
                .get(&uid)
                .and_then(|m| m.values().next())
                .and_then(|seat| seat.closing.as_ref())
            && tokio::time::Instant::now() < *deadline
        {
            let deadline = *deadline;
            let mut released = closing.subscribe();
            drop(hub);
            let _ = tokio::time::timeout_at(deadline, released.changed()).await;
            hub = self.inner.lock().await;
        }
        let mode = hub.outputs.mode(&uid);
        if mode != "single" {
            return Ok(json!({"playbackMode":mode,"snapshot":null}));
        }
        let row = self
            .store
            .call(move |c| {
                one(
                    c,
                    "SELECT r.queue,p.* FROM playback_resume r
                     JOIN playback_progress p USING(user_id)
                     JOIN sessions s ON s.user_id=r.user_id AND s.digest=? AND s.expires_at>?
                     WHERE r.user_id=?",
                    params![session, crate::db::now(), uid],
                )
            })
            .await?;
        drop(hub);
        let saved = row.and_then(|r| snapshot(r, &user.access, enabled));
        Ok(json!({"playbackMode":mode,"snapshot":saved}))
    }
}
