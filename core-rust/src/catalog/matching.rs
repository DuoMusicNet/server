//! Resolve *descriptions*, never foreign IDs, against the current user's
//! libraries. The caller still needs a normal playback session for each item.
use super::{Access, Catalog, Driver, Local};
use crate::{
    auth::User,
    error::{ApiError, Result},
    music_ref::{self, fold},
};
use futures_util::{StreamExt, stream};
use rusqlite::params;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

fn string<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
fn same(a: &Value, b: &Value, k: &str) -> bool {
    a[k].as_str().is_some_and(|s| !s.is_empty() && s == b[k])
}
fn different(a: &Value, b: &Value, k: &str) -> bool {
    a[k].is_string() && b[k].is_string() && a[k] != b[k]
}
fn edition(s: &str) -> bool {
    s.split_whitespace().any(|w| {
        matches!(
            w,
            "live"
                | "vivo"
                | "directo"
                | "remaster"
                | "remastered"
                | "remasterizado"
                | "remasterizada"
                | "remix"
                | "acoustic"
                | "acustico"
                | "acustica"
                | "version"
                | "instrumental"
                | "demo"
                | "karaoke"
                | "edit"
                | "mono"
                | "stereo"
                | "cover"
                | "sped"
                | "slowed"
        )
    })
}
fn labels(song: &Value) -> (String, String) {
    (fold(string(song, "title")), fold(string(song, "artist")))
}
/// The threshold of 90 is a promise that an item can be selected automatically.
/// Ambiguous editions and contradictory data need an explicit listener choice.
fn score(want: &Value, found: &Value) -> Option<(u8, &'static str)> {
    let have = music_ref::song(found).ok()?;
    let (title, artist) = labels(want);
    let (label, name) = labels(&have);
    let duration = |t: &Value| t["duration"].as_f64().unwrap_or(0.);
    let timed = duration(want) > 0. && duration(&have) > 0.;
    let difference = (duration(want) - duration(&have)).abs();
    let conflict = different(want, &have, "recordingId") || different(want, &have, "isrc");
    let provider = ["deezer", "appleMusic", "spotify"]
        .iter()
        .any(|p| same(&want["externalIds"], &have["externalIds"], p));
    let identity = if same(want, &have, "recordingId") {
        Some((100, "recordingId"))
    } else if same(want, &have, "isrc") {
        Some((99, "isrc"))
    } else if provider {
        Some((98, "provider"))
    } else {
        None
    };
    if let Some(match_id) = identity {
        return Some(
            if conflict || (timed && difference > 5.) || want["explicit"] != have["explicit"] {
                (82, "conflict")
            } else {
                match_id
            },
        );
    }
    let same_artist = !artist.is_empty()
        && (name == artist
            || same(want, &have, "artistMbid")
            || found["artists"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| fold(string(r, "name")) == artist));
    if title.is_empty() || (!artist.is_empty() && !same_artist) {
        return None;
    }
    if title != label {
        if same_artist
            && (label.starts_with(&format!("{title} ")) || title.starts_with(&format!("{label} ")))
            && (edition(&title) || edition(&label))
        {
            return Some((55, "version"));
        }
        return None;
    }
    if !same_artist || conflict || want["explicit"] != have["explicit"] {
        return Some((68, "conflict"));
    }
    if timed && difference > 2.0 {
        return Some((70, "duration"));
    }
    let album = fold(string(want, "album"));
    let other = fold(string(&have, "album"));
    let same_album = (!album.is_empty() && album == other) || same(want, &have, "releaseId");
    let versions = fold(string(want, "edition")) != fold(string(&have, "edition"))
        || !same_album && (edition(&album) || edition(&other))
        || different(want, &have, "releaseId");
    if versions {
        return Some((77, "version"));
    }
    if timed && same_album {
        Some((96, "album"))
    } else if timed && (album.is_empty() || other.is_empty()) {
        Some((92, "duration"))
    } else if timed {
        Some((86, "differentAlbum"))
    } else if same_album {
        Some((83, "album"))
    } else {
        Some((74, "labels"))
    }
}
pub(crate) fn matches(want: &Value, found: &Value) -> bool {
    score(want, found).is_some_and(|(score, _)| score >= 90)
}
fn add(out: &mut Vec<Value>, want: &Value, found: &Value, access: &Access, local: bool) {
    if !access.permitted_track(found)
        || found["audioStatus"] == "unavailable"
        || access.check(string(found, "id")).is_err()
        || out.iter().any(|r| r["track"]["id"] == found["id"])
    {
        return;
    }
    if let Some((score, reason)) = score(want, found) {
        out.push(json!({"track":found,"score":score,"reason":reason,"local":local}));
        out.sort_by_key(|r| {
            std::cmp::Reverse((
                r["score"].as_u64(),
                r["local"] == true,
                r["track"]["sampleRate"].as_u64(),
            ))
        });
        out.truncate(6);
    }
}
async fn local_matches(
    local: &Arc<Local>,
    tracks: Arc<Vec<Value>>,
    access: Access,
) -> Result<Vec<Vec<Value>>> {
    local.read(move|c|{
        let mut exact=c.prepare_cached("SELECT i.body FROM items i WHERE i.id IN (
             SELECT id FROM track_keys WHERE recording=?1 UNION SELECT id FROM track_keys WHERE isrc=?2
             UNION SELECT id FROM track_keys WHERE title=?3 AND artist=?4) LIMIT 48")?;
        let mut alternatives=c.prepare_cached("SELECT i.body FROM track_keys k JOIN items i ON i.id=k.id
             WHERE k.title>=?1 AND k.title<?2 AND (k.artist=?3 OR k.title=?1) ORDER BY k.title LIMIT 32")?;
        let mut matches=Vec::with_capacity(tracks.len());
        for track in tracks.iter() {
            let (title,artist)=labels(track);
            let mut candidates=vec![];
            let mut collect=|mut rows:rusqlite::Rows<'_>|->Result<()>{
                while let Some(row)=rows.next()? {
                    let s=row.get_ref(0)?.as_str().map_err(|_|ApiError::new(503,"INDEX_UNAVAILABLE"))?;
                    if let Ok(value)=serde_json::from_str::<Value>(s){add(&mut candidates,track,&value,&access,true);}
                }
                Ok(())
            };
            collect(exact.query(params![track["recordingId"].as_str(),track["isrc"].as_str(),title,artist])?)?;
            if !title.is_empty() {
                let base=title.split_once(" ").and_then(|_|title.split_whitespace().position(edition))
                    .filter(|n|*n>0).map(|n| title.split_whitespace().take(n).collect::<Vec<_>>().join(" ")).unwrap_or(title);
                // Only an exact title and a space-delimited edition suffix match this range.
                collect(alternatives.query(params![base,format!("{base}!"),artist])?)?;
            }
            matches.push(candidates);
        }
        Ok(matches)
    }).await
}

// Cap work for a single account as well as pressure on the local module. The
// underlying module still enforces its own connection and payload limits.
static WORK: Semaphore = Semaphore::const_new(8);
static BUDGET: LazyLock<Mutex<HashMap<String, (Instant, u32)>>> = LazyLock::new(Default::default);
fn reserve(user: &str, amount: u32) -> Result<()> {
    let mut budget = BUDGET.lock().unwrap_or_else(|e| e.into_inner());
    if budget.len() > 4096 {
        budget.retain(|_, (when, _)| when.elapsed() < Duration::from_secs(60));
    }
    let slot = budget
        .entry(user.to_string())
        .or_insert_with(|| (Instant::now(), 0));
    if slot.0.elapsed() >= Duration::from_secs(60) {
        *slot = (Instant::now(), 0);
    }
    if slot.1 + amount > 240 {
        return Err(ApiError::new(429, "MATCH_RATE_LIMIT"));
    }
    slot.1 += amount;
    Ok(())
}

impl Catalog {
    pub(crate) async fn match_tracks(&self, user: &User, body: &Value) -> Result<Value> {
        let _slot = WORK
            .try_acquire()
            .map_err(|_| ApiError::new(429, "MATCH_BUSY"))?;
        let modules = body["modules"] == true;
        let tracks = Arc::new(music_ref::songs(
            &body["tracks"],
            if modules { 16 } else { 80 },
        )?);
        if tracks.is_empty() {
            return Err(ApiError::invalid("Expected tracks"));
        }
        let filter = body["source"].as_str().filter(|s| *s != "all");
        if let Some(id) = filter {
            self.source(id, &user.access)?;
        }
        let mut partial = false;
        let mut results = vec![vec![]; tracks.len()];
        let mut remotes = vec![];
        for source in &self.sources {
            if !user.access.allows(&source.id) || filter.is_some_and(|id| id != source.id) {
                continue;
            }
            match &source.driver {
                Driver::Local(local) => {
                    match local_matches(local, tracks.clone(), user.access.clone()).await {
                        Ok(choices) => {
                            for (index, found) in choices.into_iter().enumerate() {
                                for entry in found {
                                    add(
                                        &mut results[index],
                                        &tracks[index],
                                        &entry["track"],
                                        &user.access,
                                        true,
                                    );
                                }
                            }
                        }
                        Err(_) => partial = true,
                    }
                }
                Driver::Http(r) if modules => remotes.push(r),
                _ => {}
            }
        }
        let mut jobs = vec![];
        for (index, t) in tracks.iter().enumerate() {
            if results[index]
                .first()
                .is_some_and(|v| v["score"].as_u64().unwrap_or_default() >= 90)
                && body["alternatives"] != true
            {
                continue;
            }
            for remote in &remotes {
                if jobs.len() >= 48 {
                    partial = true;
                    break;
                }
                let query = format!("{} {}", string(t, "artist"), string(t, "title"))
                    .trim()
                    .chars()
                    .take(180)
                    .collect::<String>();
                let label = string(t, "title").chars().take(180).collect::<String>();
                jobs.push((index, Arc::clone(remote), query, label, user.id.clone()));
            }
        }
        if !jobs.is_empty() {
            reserve(&user.id, jobs.len() as u32)?;
            let target = tokio::time::Instant::now() + Duration::from_secs(12);
            let mut queue = stream::iter(jobs.into_iter().map(
                |(index, r, query, label, account)| async move {
                    let caps = r.capabilities(false).await?;
                    if caps["audio"] != true || caps["search"] != true {
                        return Ok((index, json!({})));
                    }
                    let mut found = r.discover(Some(&query)).await?;
                    // Older search modules match a contiguous string, so artist +
                    // title may fail even when the exact title is available.
                    if label != query
                        && label.chars().count() >= 3
                        && found["tracks"].as_array().is_some_and(|s| s.is_empty())
                    {
                        reserve(&account, 1)?;
                        found = r.discover(Some(&label)).await?;
                    }
                    Ok::<_, ApiError>((index, found))
                },
            ))
            .buffer_unordered(4);
            loop {
                match tokio::time::timeout_at(target, queue.next()).await {
                    Ok(None) => break,
                    Ok(Some(Err(_))) => partial = true,
                    Err(_) => {
                        partial = true;
                        break;
                    }
                    Ok(Some(Ok((index, data)))) => {
                        for t in data["tracks"].as_array().into_iter().flatten() {
                            add(&mut results[index], &tracks[index], t, &user.access, false);
                        }
                    }
                }
            }
        }
        let matches = results
            .into_iter()
            .enumerate()
            .map(|(index, choices)| {
                let score = choices
                    .first()
                    .and_then(|v| v["score"].as_u64())
                    .unwrap_or_default();
                let state = match score {
                    98.. => "exact",
                    90.. => "likely",
                    0 => "missing",
                    _ => "review",
                };
                json!({"index":index,"key":tracks[index]["key"],"state":state,"choices":choices})
            })
            .collect::<Vec<_>>();
        Ok(json!({"matches":matches,"partial":partial}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edition_and_identifier_conflicts_need_a_listener() {
        let track = json!({"title":"Costa","artist":"Brúma","album":"Sal","duration":180.0,"isrc":"ESABC2500012"});
        let want = music_ref::song(&track).unwrap();
        assert_eq!(score(&want, &track), Some((99, "isrc")));
        let mut other = json!({"title":"Costa","artist":"bruma","album":"Sal","duration":181.0});
        assert!(matches(&want, &other));
        other["album"] = json!("Sal (Remastered)");
        assert!(!matches(&want, &other));
        other["album"] = json!("Sal");
        other["duration"] = json!(183.0);
        assert!(!matches(&want, &other));
        other["isrc"] = json!("ESABC2500013");
        other["duration"] = json!(180.0);
        assert!(!matches(&want, &other));
        other["artist"] = json!("Distinto");
        assert_eq!(score(&want, &other), None);
    }
}
