//! Personal mixes from a bounded sample of accessible catalogs. This code
//! never contacts modules or exports listening history to the directory.
use super::{Catalog, Driver, Local};
use crate::{
    auth::{User, digest},
    db::{Store, now, rows},
    error::{ApiError, Result},
    music_ref::fold,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const DAY: i64 = 86_400_000;
#[derive(Default)]
struct Taste {
    followed: HashMap<String, i64>,
    artists: HashSet<String>,
    genres: HashSet<String>,
    familiar: HashSet<String>,
    trends: Vec<Value>,
}

fn text<'a>(item: &'a Value, k: &str) -> &'a str {
    item[k].as_str().unwrap_or_default()
}
fn interests(c: &Connection, user: &User, ids: &[String]) -> Result<Taste> {
    let mut taste = Taste::default();
    let allowed = json!(ids).to_string();
    for row in rows(
        c,
        "SELECT name,added_at FROM follows WHERE user_id=?1
        AND substr(artist_id,1,instr(artist_id,':')-1) IN(SELECT value FROM json_each(?2))
        ORDER BY added_at DESC LIMIT 1000",
        params![user.id, allowed],
    )? {
        let artist = fold(text(&row, "name"));
        taste.artists.insert(artist.clone());
        taste
            .followed
            .insert(artist, row["added_at"].as_i64().unwrap_or_default());
    }
    for row in rows(c,"SELECT data FROM (
         SELECT metadata AS data,updated AS at FROM listening_log WHERE user_id=?1 AND source IN(SELECT value FROM json_each(?2))
         UNION ALL SELECT snapshot,added_at FROM favorites WHERE user_id=?1 AND
            substr(track_id,1,instr(track_id,':')-1) IN(SELECT value FROM json_each(?2)))
         ORDER BY at DESC LIMIT 400",params![user.id,allowed])? {
        let Ok(item)=serde_json::from_str::<Value>(text(&row,"data")) else{continue};
        if !user.access.permitted_track(&item){continue;}
        taste.familiar.insert(text(&item,"id").to_owned());
        let artist=fold(text(&item,"artist"));
        if !artist.is_empty() && taste.artists.len()<1200{taste.artists.insert(artist);}
        let genre=text(&item,"genre").trim().to_lowercase();
        if !genre.is_empty(){taste.genres.insert(genre);}
    }
    // Count distinct consenting listeners after their opt-in, not plays from
    // the administrative statistics panel. Resolve canonical metadata below.
    taste.trends=rows(c,"SELECT l.track AS id,count(DISTINCT l.user_id) AS listeners FROM listening_log l
          JOIN collection_preferences p ON p.user_id=l.user_id
          WHERE l.started>=p.trends_since AND l.started>=?1 AND l.played_ms>=1000
          AND l.source IN (SELECT value FROM json_each(?2))
          GROUP BY l.track HAVING count(DISTINCT l.user_id)>=3 ORDER BY listeners DESC,max(l.updated) DESC LIMIT 35",
          params![now()-7*DAY,allowed])?;
    Ok(taste)
}

#[derive(Default)]
struct Pool {
    genres: HashMap<String, u64>,
    moods: HashMap<String, u64>,
    decades: HashMap<String, u64>,
    items: HashMap<String, Value>,
}
#[derive(Clone, Default)]
struct Filter {
    genre: String,
    mood: String,
    decade: i64,
    artist: String,
    clean: bool,
}
fn query_filter(query: &str, clean: bool) -> Result<Filter> {
    let mut filter = Filter {
        clean,
        ..Default::default()
    };
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if value.chars().count() > 220 || value.chars().any(char::is_control) {
            return Err(ApiError::invalid("Invalid discovery filter."));
        }
        match key.as_ref() {
            "genre" => filter.genre = value.into_owned(),
            "mood" => filter.mood = value.into_owned(),
            "artist" => filter.artist = fold(&value),
            "decade" => {
                filter.decade = value
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n == 0 || (1000..=2990).contains(n) && n % 10 == 0)
                    .ok_or_else(|| ApiError::invalid("Invalid decade."))?
            }
            _ => return Err(ApiError::invalid("Unknown filter.")),
        }
    }
    Ok(filter)
}
fn seed(user: &str, bucket: i64) -> i64 {
    let key = digest(&format!("{user}:{bucket}"));
    i64::from_str_radix(&key[..7], 16).unwrap_or_default() | 1
}
fn merge(to: &mut HashMap<String, u64>, from: HashMap<String, u64>) {
    for (k, v) in from {
        *to.entry(k).or_default() += v;
    }
}
fn facets(data: HashMap<String, u64>) -> Vec<Value> {
    let mut rows: Vec<_> = data.into_iter().collect();
    rows.sort_by(|(a, n), (b, m)| m.cmp(n).then(a.cmp(b)));
    rows.into_iter()
        .take(80)
        .map(|(name, count)| json!({"name":name,"count":count}))
        .collect()
}
async fn sample(
    local: &Arc<Local>,
    f: Filter,
    artists: String,
    daily: i64,
    weekly: i64,
) -> Result<Pool> {
    local.read(move|c|{
        let mut pool=Pool::default();
        for (field,counts) in [("genre",&mut pool.genres),("mood",&mut pool.moods),("decade",&mut pool.decades)]{
            let sql=format!("SELECT cast({field} AS TEXT) AS label,count(*) AS n FROM track_facets WHERE (?1=0 OR restricted=0)
                  GROUP BY {field} ORDER BY n DESC LIMIT 80");
            for row in rows(c,&sql,[f.clean])?{
                let name=text(&row,"label");
                if !name.is_empty() && name!="0"{counts.insert(name.to_string(),row["n"].as_u64().unwrap_or(0));}
            }
        }
        let base="SELECT id,artist,genre,added FROM track_facets WHERE (?1=0 OR restricted=0)
            AND (?2='' OR genre=?2) AND (?3='' OR mood=?3) AND (?4=0 OR decade=?4) AND (?5='' OR artist=?5)";
        for (order,arg,bucket) in [
            ("ORDER BY (rowid*?6)%2147483647 LIMIT 128",json!(daily),"daily"),
            ("ORDER BY (rowid*?6)%2147483647 LIMIT 128",json!(weekly),"weekly"),
            ("AND added>?6 ORDER BY added DESC,id LIMIT 80",json!(0),"recent"),
            ("AND artist IN(SELECT value FROM json_each(?6)) ORDER BY added DESC,id LIMIT 120",json!(artists),"affinity")
        ]{
            let arg=match arg.as_i64(){Some(n)=>rusqlite::types::Value::Integer(n),None=>rusqlite::types::Value::Text(arg.as_str().unwrap_or_default().into())};
            let sql=format!("{base} {order}");
            for row in rows(c,&sql,params![f.clean,f.genre,f.mood,f.decade,f.artist,arg])?{
                pool.items.entry(text(&row,"id").to_owned()).or_insert(row)[bucket]=json!(true);
            }
        }
        Ok(pool)
    }).await
}

fn mix(pool: &Pool, taste: &Taste, seed: i64, weekly: bool) -> Vec<String> {
    let tag = if weekly { "weekly" } else { "daily" };
    let mut ranked = vec![];
    for (id, item) in &pool.items {
        let favorite = taste.artists.contains(text(item, "artist"));
        let genre = taste.genres.contains(&text(item, "genre").to_lowercase());
        let known = taste.familiar.contains(id);
        if item[tag] != true && item["affinity"] != true {
            continue;
        }
        let affinity = if weekly {
            (if known { 0 } else { 3 }) + i64::from(genre) + i64::from(!favorite)
        } else {
            2 * i64::from(favorite) + i64::from(genre) + i64::from(known)
        };
        let hash = digest(&format!("{id}:{seed}"));
        let score = affinity * 100 + i64::from_str_radix(&hash[..4], 16).unwrap_or_default() % 280;
        ranked.push((score, hash, id, text(item, "artist")));
    }
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    let mut counts = HashMap::new();
    let mut selected = vec![];
    let mut rest = vec![];
    for (_, _, id, artist) in ranked {
        let seen = counts.entry(artist).or_insert(0_u32);
        *seen += 1;
        if *seen <= 3 {
            selected.push(id.to_owned())
        } else {
            rest.push(id.to_owned())
        }
    }
    selected.extend(rest);
    selected.truncate(30);
    selected
}

impl Catalog {
    pub(crate) async fn discovery(&self, db: &Store, user: User, query: &str) -> Result<Value> {
        let filter = query_filter(query, user.access.clean_only)?;
        let locals = self
            .sources
            .iter()
            .filter_map(|s| match &s.driver {
                Driver::Local(local) if user.access.allows(&s.id) => Some(local),
                _ => None,
            })
            .collect::<Vec<_>>();
        let ids = locals.iter().map(|l| l.id.clone()).collect::<Vec<_>>();
        let now = now();
        let today = now / DAY;
        let daily = seed(&user.id, today);
        let weekly = seed(&user.id, (today + 3) / 7);
        let u = user.clone();
        let taste = db.call(move |c| interests(c, &u, &ids)).await?;
        let artists = json!(taste.artists).to_string();
        let mut pool = Pool::default();
        for local in locals {
            let part = sample(local, filter.clone(), artists.clone(), daily, weekly).await?;
            merge(&mut pool.genres, part.genres);
            merge(&mut pool.moods, part.moods);
            merge(&mut pool.decades, part.decades);
            pool.items.extend(part.items);
        }
        let day = mix(&pool, &taste, daily, false);
        let week = mix(&pool, &taste, weekly, true);
        let mut fresh = pool
            .items
            .iter()
            .filter_map(|(id, r)| {
                let added = r["added"].as_i64()?;
                (added > 0).then_some((added, id.clone(), text(r, "artist")))
            })
            .collect::<Vec<_>>();
        fresh.sort_unstable_by(|a, b| b.cmp(a));
        let radar = fresh
            .iter()
            .filter(|(at, _, artist)| {
                taste
                    .followed
                    .get(*artist)
                    .is_some_and(|since| at > since && *at > now - 90 * DAY)
            })
            .map(|(_, id, _)| id.clone())
            .take(50)
            .collect::<Vec<_>>();
        let recent = fresh
            .into_iter()
            .map(|(_, id, _)| id)
            .take(40)
            .collect::<Vec<_>>();
        let ids = day
            .iter()
            .chain(&week)
            .chain(&recent)
            .chain(&radar)
            .map(String::as_str)
            .chain(taste.trends.iter().map(|t| text(t, "id")))
            .collect::<HashSet<_>>();
        let catalog = self
            .resolve(
                "tracks",
                &ids.into_iter().collect::<Vec<_>>(),
                &user.access,
                false,
            )
            .await?;
        let tracks = |ids: &[String]| {
            ids.iter()
                .filter_map(|id| catalog.get(id))
                .collect::<Vec<_>>()
        };
        let trends = taste
            .trends
            .iter()
            .filter_map(|r| {
                let item = catalog.get(text(r, "id"))?;
                Some(json!({"track":item,"listeners":r["listeners"]}))
            })
            .collect::<Vec<_>>();
        Ok(
            json!({"daily":tracks(&day),"weekly":tracks(&week),"recent":tracks(&recent),"radar":tracks(&radar),
            "personalized":!taste.artists.is_empty()||!taste.familiar.is_empty(),"trends":trends,
            "genres":facets(pool.genres),"moods":facets(pool.moods),"decades":facets(pool.decades)}),
        )
    }
}
