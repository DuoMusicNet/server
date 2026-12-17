use super::{
    ApiError, App, Method, Request, Result, User, Value, body, db, json, library, methods, one,
    rows, transaction,
};
use rusqlite::{Connection, params};

const MAX: usize = 500;
fn invalid() -> ApiError {
    ApiError::invalid("Invalid shared playlist.")
}
fn summary(c: &Connection, list: &str, viewer: &str, allowed: &str) -> Result<Value> {
    let mut row=one(c,"SELECT l.id,l.name,l.revision,l.updated,l.creator=? AS mine,coalesce(g.username,u.username) AS creator
        FROM shared_lists l JOIN users u ON u.id=l.creator LEFT JOIN local_grants g ON l.grant_id=g.id
        WHERE l.id=? AND (g.id IS NULL OR g.state='active')",params![viewer,list])?.ok_or_else(ApiError::missing)?;
    let songs = rows(
        c,
        "SELECT s.body,s.contributor=?1 AS own FROM shared_songs s
        WHERE list_id=?2 AND source IN(SELECT value FROM json_each(?3)) ORDER BY position",
        params![viewer, list, allowed],
    )?;
    let tracks = songs
        .into_iter()
        .map(|r| {
            let track: Value = serde_json::from_str(r["body"].as_str().ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
            Ok(json!({"track":track,"mine":r["own"]==1}))
        })
        .collect::<Result<Vec<_>>>()?;
    row["mine"] = json!(row["mine"] == 1);
    row["tracks"] = json!(tracks);
    Ok(row)
}
fn add(c: &Connection, list: &str, user: &str, items: &[Value]) -> Result<()> {
    let mut count: i64 = c.query_row(
        "SELECT COALESCE(MAX(position),-1)+1 FROM shared_songs WHERE list_id=?",
        [list],
        |r| r.get(0),
    )?;
    let mut insert = c.prepare_cached("INSERT OR IGNORE INTO shared_songs VALUES(?,?,?,?,?,?)")?;
    for t in items {
        let id = t["id"].as_str().ok_or_else(invalid)?;
        let source = library::reference(id)?;
        let written = insert.execute(params![list, id, source, t.to_string(), count, user])?;
        count += written as i64;
    }
    if c.query_row(
        "SELECT count(*) FROM shared_songs WHERE list_id=?",
        [list],
        |r| r.get::<_, usize>(0),
    )? > MAX
    {
        return Err(ApiError::limit());
    }
    Ok(())
}

pub(super) async fn handle(
    state: &App,
    user: User,
    session: String,
    mut sources: Vec<String>,
    request: Request,
) -> Result<Value> {
    let store = &state.store;
    let origin = &state.public_url;
    let clean = user.access.clean_only;
    sources.retain(|v| user.access.allows(v));
    let path = request
        .uri()
        .path()
        .trim_start_matches("/api/v1/library/shared")
        .trim_start_matches('/');
    let method = request.method().clone();
    let id = if path.is_empty() {
        None
    } else {
        Some(
            uuid::Uuid::parse_str(path)
                .map_err(|_| ApiError::missing())?
                .to_string(),
        )
    };
    let allowed = json!(sources).to_string();
    let uid = user.id;
    if method == Method::GET {
        return store.call(move|c|match id{
            Some(list)=>summary(c,&list,&uid,&allowed),
            None=>{
                let mut items=rows(c,"SELECT l.id,l.name,l.revision,l.updated,l.creator=?1 AS mine,
                  coalesce(g.username,u.username) AS creator,(SELECT count(*) FROM shared_songs s
                    WHERE s.list_id=l.id AND s.source IN(SELECT value FROM json_each(?2)) AND (?3=0 OR coalesce(json_extract(s.body,'$.explicit'),0)=0)) AS trackCount
                  FROM shared_lists l JOIN users u ON u.id=l.creator LEFT JOIN local_grants g ON l.grant_id=g.id
                  WHERE g.id IS NULL OR g.state='active' ORDER BY l.updated DESC LIMIT 256",params![uid,allowed,clean])?;
                for item in &mut items{item["mine"]=json!(item["mine"]==1)}
                Ok(json!({"items":items}))
            }
        }).await;
    }
    methods(
        &method,
        if id.is_none() {
            &["POST"]
        } else {
            &["PATCH", "DELETE"]
        },
    )?;
    let mut b = body(request, 1024 * 1024).await?;
    super::artwork_urls(&mut b, origin, true);
    let action = if id.is_none() {
        "create"
    } else if method == Method::DELETE {
        "delete"
    } else {
        b["action"].as_str().ok_or_else(invalid)?
    }
    .to_string();
    let tracks = if matches!(action.as_str(), "create" | "append") {
        if b["tracks"].as_array().is_some_and(|v| v.len() > MAX) {
            return Err(ApiError::limit());
        }
        if b.get("tracks").is_some() {
            let canonical = super::canonical_tracks(state, "", &user.access, &b["tracks"]).await?;
            library::tracks(Some(&canonical))?
        } else {
            vec![]
        }
    } else {
        vec![]
    };
    if tracks.len() > MAX {
        return Err(ApiError::limit());
    }
    for t in &tracks {
        let provider = library::reference(t["id"].as_str().ok_or_else(invalid)?)?;
        if !sources.iter().any(|i| i == provider) {
            return Err(ApiError::missing());
        }
        // Never attach artwork or an artist from a different library.
        for key in ["albumId", "artistId"] {
            if let Some(value) = t[key].as_str()
                && library::reference(value)? != provider
            {
                return Err(invalid());
            }
        }
        for key in ["coverUrl", "coverUrlHi"] {
            if let Some(path) = t[key].as_str()
                && !path.starts_with(&format!("/api/v1/catalog/artwork/{provider}%3A"))
            {
                return Err(invalid());
            }
        }
        for a in t["artists"].as_array().into_iter().flatten() {
            if let Some(value) = a["id"].as_str().filter(|v| !v.is_empty())
                && library::reference(value)? != provider
            {
                return Err(invalid());
            }
        }
    }
    store.call(move|c|transaction(c,|c|{
        let ts=db::now();
        let lease=one(c,"SELECT l.grant_id FROM sessions s LEFT JOIN linked_sessions l ON l.digest=s.digest
            WHERE s.user_id=? AND s.digest=? AND s.expires_at>?",params![uid,session,ts])?.ok_or_else(ApiError::unauthenticated)?;
        let Some(list)=id else{
            if c.query_row("SELECT COUNT(*) FROM shared_lists",[],|r|r.get::<_,usize>(0))?>=256 ||
                c.query_row("SELECT COUNT(*) FROM shared_lists WHERE creator=?",[&uid],|r|r.get::<_,usize>(0))?>=32{return Err(ApiError::limit())}
            let list=uuid::Uuid::new_v4().to_string();
            c.execute("INSERT INTO shared_lists VALUES(?,?,?,?,1,?)",params![list,uid,lease["grant_id"].as_str(),library::name(&b)?,ts])?;
            add(c,&list,&uid,&tracks)?;
            return summary(c,&list,&uid,&allowed)
        };
        let row=one(c,"SELECT creator,revision FROM shared_lists WHERE id=?",[&list])?.ok_or_else(ApiError::missing)?;
        if action!="append"&&row["revision"]!=b["revision"]{return Err(ApiError::new(409,"SHARED_LIST_CHANGED"))}
        let owner=row["creator"]==uid || user.role=="admin";
        match action.as_str(){
            "delete" if owner=>{
                c.execute("DELETE FROM shared_lists WHERE id=?",[&list])?;
                return Ok(json!({"ok":true}))
            }
            "rename" if owner=>{c.execute("UPDATE shared_lists SET name=? WHERE id=?",params![library::name(&b)?,list])?;}
            "append" if !tracks.is_empty()=>{add(c,&list,&uid,&tracks)?;}
            "remove"=>{
                let key=b["trackId"].as_str().ok_or_else(invalid)?;
                if c.execute("DELETE FROM shared_songs WHERE list_id=? AND track=? AND (contributor=? OR ?)
                    AND source IN(SELECT value FROM json_each(?))",params![list,key,uid,owner,allowed])?!=1{return Err(ApiError::missing())}
            }
            "move" if owner=>{
                let read=|key:&str|->Result<i64>{
                    let tid=b[key].as_str().ok_or_else(invalid)?;
                    let row=one(c,"SELECT position FROM shared_songs WHERE list_id=? AND track=? AND source IN(SELECT value FROM json_each(?))",
                        params![list,tid,allowed])?.ok_or_else(ApiError::missing)?;
                    row["position"].as_i64().ok_or_else(invalid)
                };
                let (a,b)=(read("from")?,read("to")?);
                c.execute("UPDATE shared_songs SET position=CASE WHEN position=?1 THEN ?2 ELSE ?1 END
                    WHERE list_id=?3 AND position IN(?1,?2)",params![a,b,list])?;
            }
            _=>return Err(ApiError::new(403,"PLAYLIST_OWNER_REQUIRED"))
        }
        c.execute("UPDATE shared_lists SET revision=revision+1,updated=? WHERE id=?",params![ts,list])?;
        summary(c,&list,&uid,&allowed)
    })).await
}
