//! Private per-node organization, independent of social publishing.
use super::{
    ApiError, App, Backend, Method, Request, Result, User, Value, body, canonical_tracks, db, json,
    library, methods, one, rows, transaction,
};
use rusqlite::{Connection, params};

fn invalid() -> ApiError {
    ApiError::invalid("Invalid collection item.")
}
fn field<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
fn allowed_snapshot(user: &User, ids: &[String], item: &Value) -> bool {
    let id = field(item, "id");
    user.access.permitted_track(item)
        && library::reference(id)
            .is_ok_and(|src| ids.iter().any(|s| s == src) && user.access.allows(src))
}
fn list(c: &Connection, user: &User, ids: &[String]) -> Result<Value> {
    let prefs = one(
        c,
        "SELECT trends_since,preferred FROM collection_preferences WHERE user_id=?",
        [&user.id],
    )?
    .unwrap_or_default();
    let folders = rows(
        c,
        "SELECT id,name,updated FROM collection_folders WHERE user_id=? ORDER BY name",
        [&user.id],
    )?;
    let data=rows(c,"SELECT c.kind,c.resource AS id,c.folder,c.tags,c.pinned,c.later,c.updated,
          CASE WHEN c.kind='playlist' THEN json_object('id',p.id,'title',p.name) ELSE c.snapshot END AS item
          FROM collection_items c LEFT JOIN playlists p ON c.kind='playlist' AND p.id=c.resource AND p.user_id=c.user_id
          WHERE c.user_id=? ORDER BY c.pinned DESC,c.updated DESC",[&user.id])?;
    let mut items = vec![];
    for mut item in data {
        item["item"] = serde_json::from_str(field(&item, "item")).map_err(|_| invalid())?;
        if item["kind"] != "playlist" && !allowed_snapshot(user, ids, &item["item"]) {
            continue;
        }
        item["tags"] = serde_json::from_str(field(&item, "tags")).map_err(|_| invalid())?;
        for key in ["pinned", "later"] {
            item[key] = json!(item[key] == 1);
        }
        items.push(item)
    }
    Ok(
        json!({"folders":folders,"items":items,"preferred":field(&prefs,"preferred"),"trends":prefs["trends_since"].is_number()}),
    )
}
fn history(c: &Connection, user: &User, id: &str) -> Result<Value> {
    let current = one(
        c,
        "SELECT name,updated_at AS revision FROM playlists WHERE id=? AND user_id=?",
        [id, &user.id],
    )?
    .ok_or_else(ApiError::missing)?;
    let versions = rows(
        c,
        "SELECT revision,name,json_array_length(tracks) AS count FROM playlist_versions
            WHERE playlist=? AND revision<? ORDER BY revision DESC LIMIT 20",
        params![id, current["revision"].as_i64()],
    )?;
    Ok(json!({"current":current,"versions":versions}))
}
async fn restore(state: &App, user: User, b: Value) -> Result<Value> {
    let id = field(&b, "id").to_owned();
    let from = b["version"].as_i64().ok_or_else(invalid)?;
    let revision = b["revision"].as_i64().ok_or_else(invalid)?;
    let owner = user.id.clone();
    let key = id.clone();
    let previous=state.store.call(move|c|one(c,"SELECT v.name,v.tracks FROM playlist_versions v JOIN playlists p ON p.id=v.playlist
        WHERE v.playlist=? AND v.revision=? AND p.user_id=?",params![key,from,owner])?.ok_or_else(ApiError::missing)).await?;
    let keys =
        serde_json::from_str::<Vec<String>>(field(&previous, "tracks")).map_err(|_| invalid())?;
    let raw = Value::Array(keys.into_iter().map(|key| json!({"id":key})).collect());
    let resolved = canonical_tracks(state, "", &user.access, &raw).await?;
    state
        .store
        .call(move |c| {
            library::restore(
                c,
                &user.id,
                &id,
                revision,
                field(&previous, "name"),
                resolved,
                &user.access,
            )
        })
        .await
}
fn checked_name(name: &str, size: usize) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > size || name.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(name)
}
fn save(c: &Connection, user: &User, b: &Value, snapshot: Option<Value>) -> Result<Value> {
    let now = db::now();
    let id = field(b, "id");
    let uid = &user.id;
    match field(b, "action") {
        "folder" => {
            let name = checked_name(field(b, "name"), 60)?;
            if id.is_empty()
                && c.query_row(
                    "SELECT count(*) FROM collection_folders WHERE user_id=?",
                    [uid],
                    |r| r.get::<_, usize>(0),
                )? >= 100
            {
                return Err(ApiError::limit());
            }
            let key = if id.is_empty() {
                uuid::Uuid::new_v4().to_string()
            } else {
                id.to_owned()
            };
            let changed = if id.is_empty() {
                c.execute(
                    "INSERT OR IGNORE INTO collection_folders VALUES(?,?,?,?)",
                    params![key, uid, name, now],
                )?
            } else {
                c.execute("UPDATE OR IGNORE collection_folders SET name=?,updated=? WHERE user_id=? AND id=?",params![name,now,uid,key])?
            };
            if changed == 0 {
                return Err(ApiError::new(409, "FOLDER_CONFLICT"));
            }
            return Ok(json!({"id":key}));
        }
        "removeFolder" => {
            if c.execute(
                "DELETE FROM collection_folders WHERE id=? AND user_id=?",
                [id, uid],
            )? != 1
            {
                return Err(ApiError::missing());
            }
            c.execute("DELETE FROM collection_items WHERE user_id=? AND pinned=0 AND later=0 AND folder IS NULL AND tags='[]'",[uid])?;
        }
        "preferences" => {
            if let Some(trends) = b["trends"].as_bool() {
                c.execute("INSERT INTO collection_preferences(user_id,trends_since) VALUES(?1,?2)
                     ON CONFLICT(user_id) DO UPDATE SET trends_since=CASE WHEN ?2 IS NULL THEN NULL ELSE coalesce(trends_since,?2) END",
                     params![uid,trends.then_some(now)])?;
            }
            if let Some(device) = b["preferred"].as_str() {
                if !device.is_empty()
                    && (device.len() != 64
                        || !device.bytes().all(|v| v.is_ascii_hexdigit())
                        || !user.access.connect)
                {
                    return Err(invalid());
                }
                c.execute("INSERT INTO collection_preferences(user_id,preferred) VALUES(?1,?2) ON CONFLICT(user_id) DO UPDATE SET preferred=?2",[uid,device])?;
            }
        }
        "remove" => {
            c.execute(
                "DELETE FROM collection_items WHERE user_id=? AND kind=? AND resource=?",
                [uid, field(b, "kind"), id],
            )?;
        }
        "save" => {
            let kind = field(b, "kind");
            let folder = b["folder"].as_str().filter(|v| !v.is_empty());
            if let Some(folder) = folder
                && one(
                    c,
                    "SELECT 1 FROM collection_folders WHERE id=? AND user_id=?",
                    [folder, uid],
                )?
                .is_none()
            {
                return Err(ApiError::missing());
            }
            let mut tags = vec![];
            if let Some(values) = b["tags"].as_array() {
                if values.len() > 12 {
                    return Err(invalid());
                }
                for tag in values {
                    let tag = checked_name(tag.as_str().ok_or_else(invalid)?, 30)?.to_lowercase();
                    if !tags.contains(&tag) {
                        tags.push(tag)
                    }
                }
            }
            let item = if kind == "playlist" {
                one(
                    c,
                    "SELECT id FROM playlists WHERE user_id=? AND id=?",
                    [uid, id],
                )?
                .ok_or_else(ApiError::missing)?
            } else {
                snapshot.ok_or_else(invalid)?
            };
            if c.query_row("SELECT COUNT(*) FROM collection_items WHERE user_id=? AND NOT (kind=? AND resource=?)",[uid,kind,id],|r|r.get::<_,usize>(0))?>=500{return Err(ApiError::limit())}
            let pinned = b["pinned"] == true;
            let later = b["later"] == true;
            if !pinned && !later && folder.is_none() && tags.is_empty() {
                c.execute(
                    "DELETE FROM collection_items WHERE user_id=? AND kind=? AND resource=?",
                    [uid, kind, id],
                )?;
            } else {
                c.execute(
                    "INSERT OR REPLACE INTO collection_items VALUES(?,?,?,?,?,?,?,?,?)",
                    params![
                        uid,
                        kind,
                        id,
                        folder,
                        json!(tags).to_string(),
                        pinned,
                        later,
                        item.to_string(),
                        now
                    ],
                )?;
            }
        }
        _ => return Err(invalid()),
    }
    Ok(json!({"ok":true}))
}

pub(super) async fn handle(state: &App, user: User, req: Request) -> Result<Value> {
    let Backend::Native(registry) = &state.backend else {
        return Err(ApiError::missing());
    };
    let catalog = registry.live();
    methods(req.method(), &["GET", "POST"])?;
    if req.method() == Method::GET {
        let query = req.uri().query().unwrap_or_default();
        if query == "device=1" {
            return state
                .store
                .call(move |c| {
                    Ok(one(
                        c,
                        "SELECT preferred FROM collection_preferences WHERE user_id=?",
                        [user.id],
                    )?
                    .unwrap_or_else(|| json!({"preferred":""})))
                })
                .await;
        }
        let playlist = url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == "playlist")
            .map(|(_, v)| v.into_owned());
        return state
            .store
            .call(move |c| match playlist {
                Some(id) => history(c, &user, &id),
                None => list(c, &user, &catalog.ids()),
            })
            .await;
    }
    let b = body(req, 8192).await?;
    if b["action"] == "restore" {
        return restore(state, user, b).await;
    }
    let snapshot = if b["action"] == "save" && b["kind"] != "playlist" {
        let kind = match field(&b, "kind") {
            "track" => "tracks",
            "album" => "albums",
            "artist" => "artists",
            "catalogPlaylist" => "playlists",
            _ => return Err(invalid()),
        };
        let id = field(&b, "id");
        let raw = catalog.detail(kind, id, &user.access).await?;
        if kind == "tracks" {
            Some(library::track(&raw)?)
        } else {
            let raw = if kind == "artists" {
                &raw["artist"]
            } else {
                &raw
            };
            if raw["id"] != id {
                return Err(ApiError::missing());
            }
            Some(
                json!({"id":id,"title":raw["title"].as_str().or(raw["name"].as_str()),
                "artist":raw["artist"],"coverUrl":raw["coverUrl"].as_str().or(raw["imageUrl"].as_str())}),
            )
        }
    } else {
        None
    };
    state
        .store
        .call(move |c| transaction(c, |c| save(c, &user, &b, snapshot)))
        .await
}
