//! Account for audible output, never a controller's view or buffered bytes.
use super::{Output, resume::portable};
use crate::{
    connect::seconds,
    db::{Store, transaction},
    library,
};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

pub(super) struct Listen {
    id: String,
    track: String,
    index: Option<u64>,
    started: i64,
    at: i64,
    stored: i64,
    pending: i64,
    heard: bool,
    position: f64,
    duration: f64,
    playing: bool,
}

impl Listen {
    fn sample(&mut self, now: i64, position: f64) {
        // Count wall time bounded by movement of the decoder. A seek,
        // underrun, background suspension or stuck clock contributes no jump.
        let elapsed = (now - self.at).clamp(0, 20000);
        let moved = ((position - self.position) * 1000.).round() as i64;
        if self.playing && moved > 0 {
            self.pending += elapsed.min(moved);
        }
        self.position = position;
        self.at = now;
    }
}

impl Output {
    pub(super) async fn listen(
        &mut self,
        store: &Store,
        uid: &str,
        state: &Value,
        origin: &str,
        now: i64,
        single: bool,
    ) {
        let Some(id) = state["track"]["id"].as_str() else {
            return;
        };
        let index = state["queueIndex"].as_u64();
        let playing = state["playing"] == true && state["buffering"] != true;
        let position = seconds(&state["position"]).unwrap_or(0.);
        let duration = seconds(&state["duration"]).unwrap_or(0.);
        let changed = self.listen.as_ref().is_none_or(|s| {
            s.track != id
                || (index != s.index && index.is_some() && s.index.is_some() && position < 1.)
                || (s.playing
                    && playing
                    && s.duration > 2.
                    && s.position > s.duration - 1.
                    && position < 0.7)
        });
        if changed {
            if let Some(s) = self.listen.take()
                && s.heard
                && s.pending > 0
            {
                let _=store.call(move|c|{
                    c.execute("UPDATE listening_log SET played_ms=played_ms+?,updated=? WHERE play_id=?",params![s.pending,s.at,s.id])?;
                    Ok(())
                }).await;
            }
            if !playing {
                return;
            }
            self.listen = Some(Listen {
                id: uuid::Uuid::new_v4().to_string(),
                track: id.into(),
                index,
                started: now,
                at: now,
                stored: 0,
                pending: 0,
                heard: false,
                position,
                duration,
                playing,
            });
        }
        let Some(s) = self.listen.as_mut() else {
            return;
        };
        s.sample(now, position);
        let paused = s.playing && !playing;
        s.playing = playing;
        s.index = index;
        if !changed && !paused && (now - s.stored < 10000 || !playing) {
            return;
        }
        let uid = uid.to_owned();
        let digest = self.session.clone();
        let play_id = s.id.clone();
        let pending = s.pending;
        let started = s.started;
        let first = !s.heard;
        let meta = if first {
            portable(&state["track"], origin)
        } else {
            None
        };
        let result=store.call(move|c|transaction(c,|c|{
            if let Some(meta)=meta {
                let key=meta["id"].as_str().unwrap_or_default();
                let source=library::reference(key)?;
                // A Connect handoff can replace the output without starting a
                // new play. Only continue the most recent matching checkpoint.
                // Simultaneous independent players always get distinct rows.
                if single && position>=1.0 {
                    let prior:Option<String>=c.query_row("SELECT l.play_id FROM listening_log l
                        JOIN playback_progress p ON p.user_id=l.user_id AND l.track=p.track
                        JOIN sessions s ON s.user_id=l.user_id AND s.digest=?2 AND s.expires_at>?3
                        LEFT JOIN linked_sessions g ON g.digest=s.digest
                        LEFT JOIN listening_settings prefs ON prefs.user_id=s.user_id
                        WHERE l.user_id=?1 AND l.grant_id IS g.grant_id AND l.track=?4
                        AND l.updated>=?3-30000 AND p.updated>=?3-30000
                        AND abs(p.position-?5)<2.5 AND abs(l.position-?5)<12
                        AND l.play_id=(SELECT play_id FROM listening_log WHERE user_id=?1 ORDER BY updated DESC LIMIT 1)
                        AND coalesce(prefs.enabled,1)=1 AND coalesce(prefs.since,0)<l.started LIMIT 1",
                        params![uid,digest,now,key,position],|r|r.get(0)).optional()?;
                    if let Some(prior)=prior {
                        c.execute("UPDATE listening_log SET played_ms=played_ms+?,updated=?,position=? WHERE play_id=?",params![pending,now,position,prior])?;
                        return Ok((true,prior));
                    }
                }
                let written=c.execute("INSERT OR IGNORE INTO listening_log
                    (play_id,user_id,grant_id,source,track,artist,album,metadata,started,updated,played_ms,position)
                    SELECT ?,s.user_id,l.grant_id,?,?,?,?,?,?,?,?,?
                    FROM sessions s LEFT JOIN linked_sessions l ON l.digest=s.digest
                    LEFT JOIN listening_settings p ON p.user_id=s.user_id
                    WHERE s.user_id=? AND s.digest=? AND s.expires_at>? AND COALESCE(p.enabled,1)=1
                    AND COALESCE(p.since,0)<?",
                    params![play_id,source,key,meta["artist"].as_str(),meta["album"].as_str(),meta.to_string(),
                            started,now,pending,position,uid,digest,now,started])?;
                if written>0 {
                    c.execute("DELETE FROM listening_log WHERE user_id=?1 AND updated<=COALESCE(
                        (SELECT updated FROM listening_log WHERE user_id=?1 ORDER BY updated DESC LIMIT 1 OFFSET 50000),0)",[&uid])?;
                }
                return Ok((written>0,play_id))
            }
            c.execute("UPDATE listening_log SET played_ms=played_ms+?,updated=?,position=? WHERE play_id=? AND user_id=?",
                params![pending,now,position,play_id,uid])?;
            Ok((true,play_id))
        })).await;
        if let Ok((heard, current)) = result {
            s.id = current;
            s.heard = heard;
            s.stored = now;
            s.pending = 0;
        }
    }

    pub(super) async fn finish_listen(&mut self, store: &Store, body: &Value, now: i64) {
        let Some(mut point) = self.listen.take() else {
            return;
        };
        if let Some(position) = seconds(&body["position"]) {
            point.sample(now, position)
        }
        if !point.heard || point.pending <= 0 {
            return;
        }
        let _=store.call(move|c|{
            c.execute("UPDATE listening_log SET played_ms=played_ms+?,updated=?,position=? WHERE play_id=?",
                params![point.pending,now,point.position,point.id])?;
            Ok(())
        }).await;
    }
}
