//! User-scoped playlist definitions, evaluated against current grants on every read.
//! Rule fields are data. The client cannot provide SQL, origin URLs or account IDs.
use super::{
    ApiError, Method, Request, Result, Store, User, Value, body, db, json, methods, one, rows,
    transaction,
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Rule {
    days: u16,
    min_plays: u16,
    min_seconds: u16,
    max_seconds: u16,
    artist: String,
    favorites: bool,
    order: String,
    limit: u16,
}
fn invalid() -> ApiError {
    ApiError::invalid("Invalid smart playlist.")
}
fn valid(text: &str, limit: usize) -> bool {
    text.chars().count() <= limit && !text.chars().any(char::is_control)
}

fn parse(row: &mut Value) -> Result<()> {
    row["rule"] =
        serde_json::from_str(row["rule"].as_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
    Ok(())
}

fn evaluate(
    c: &Connection,
    user: &User,
    allowed: &str,
    rule: &Rule,
    now: i64,
) -> Result<Vec<Value>> {
    let start = if rule.days == 0 {
        0
    } else {
        now - rule.days as i64 * 86400000
    };
    let order = match rule.order.as_str() {
        "top" => "plays DESC,last_time DESC",
        "recent" => "last_time DESC",
        "random" => "random()",
        "rare" => "plays ASC,last_time DESC",
        _ => return Err(invalid()),
    };
    let mut query=c.prepare(&format!("WITH history AS (
       SELECT track AS id,metadata,COUNT(*) AS plays,MAX(updated) AS recent FROM listening_log
       WHERE user_id=?1 AND updated>=?2 AND source IN(SELECT value FROM json_each(?3))
       GROUP BY track
    ), candidates AS (
       SELECT id,metadata,plays,recent AS last_time FROM history WHERE ?4=0
       UNION ALL
       SELECT f.track_id,f.snapshot,coalesce(h.plays,0),coalesce(h.recent,f.added_at)
       FROM favorites f LEFT JOIN history h ON h.id=f.track_id
       WHERE f.user_id=?1 AND ?4=1 AND substr(f.track_id,1,instr(f.track_id,':')-1) IN(SELECT value FROM json_each(?3))
    )
    SELECT metadata FROM candidates WHERE plays>=?5 AND
       coalesce(json_extract(metadata,'$.duration'),0)>=?6 AND
       (?7=0 OR coalesce(json_extract(metadata,'$.duration'),0)<=?7)
    ORDER BY {order},id"))?;
    let mut result = vec![];
    let artist = rule.artist.to_lowercase();
    let mut stream = query.query(params![
        user.id,
        start,
        allowed,
        rule.favorites,
        rule.min_plays,
        rule.min_seconds,
        rule.max_seconds
    ])?;
    while let Some(row) = stream.next()? {
        let meta: String = row.get(0)?;
        let Ok(item) = serde_json::from_str::<Value>(&meta) else {
            continue;
        };
        if !user.access.permitted_track(&item)
            || !item["artist"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains(&artist)
        {
            continue;
        }
        result.push(item);
        if result.len() >= rule.limit as usize {
            break;
        }
    }
    Ok(result)
}
pub(super) async fn handle(
    store: &Store,
    user: User,
    mut sources: Vec<String>,
    request: Request,
) -> Result<Value> {
    sources.retain(|v| user.access.allows(v));
    let allowed = json!(sources).to_string();
    let path = request
        .uri()
        .path()
        .trim_start_matches("/api/v1/library/smart")
        .trim_start_matches('/');
    let id = if path.is_empty() {
        None
    } else {
        Some(
            uuid::Uuid::parse_str(path)
                .map_err(|_| ApiError::missing())?
                .to_string(),
        )
    };
    let method = request.method().clone();
    methods(
        &method,
        if id.is_some() {
            &["GET", "PATCH", "DELETE"]
        } else {
            &["GET", "POST"]
        },
    )?;
    let now = db::now();
    if method == Method::GET {
        return store.call(move|c|{
            if let Some(id)=id{
                let mut row=one(c,"SELECT id,name,rule,revision,updated FROM smart_playlists WHERE id=? AND user_id=?",params![id,user.id])?.ok_or_else(ApiError::missing)?;
                parse(&mut row)?;
                let rule:Rule=serde_json::from_value(row["rule"].clone()).map_err(|_|invalid())?;
                row["tracks"]=Value::Array(evaluate(c,&user,&allowed,&rule,now)?);
                Ok(row)
            }else{
                let mut items=rows(c,"SELECT id,name,rule,revision,updated FROM smart_playlists WHERE user_id=? ORDER BY updated DESC",[user.id])?;
                for item in &mut items{parse(item)?}
                Ok(json!({"items":items}))
            }
        }).await;
    }
    let b = body(request, 4096).await?;
    let revision = b["revision"].as_i64().unwrap_or(-1);
    if method == Method::DELETE {
        return store
            .call(move |c| {
                if c.execute(
                    "DELETE FROM smart_playlists WHERE id=? AND user_id=? AND revision=?",
                    params![id, user.id, revision],
                )? != 1
                {
                    return Err(ApiError::missing());
                }
                Ok(json!({"ok":true}))
            })
            .await;
    }
    let mut rule: Rule = serde_json::from_value(b["rule"].clone()).map_err(|_| invalid())?;
    rule.artist = rule.artist.trim().to_owned();
    if rule.days > 3650
        || rule.limit == 0
        || rule.limit > 250
        || !valid(&rule.artist, 96)
        || (rule.max_seconds != 0 && rule.max_seconds < rule.min_seconds)
    {
        return Err(invalid());
    }
    let name = b["name"].as_str().unwrap_or("").trim().to_owned();
    let preview = b["preview"] == true;
    if !valid(&name, 80) || (!preview && name.is_empty()) {
        return Err(invalid());
    }
    store.call(move|c|transaction(c,|c|{
        let tracks=evaluate(c,&user,&allowed,&rule,now)?;
        if preview{return Ok(json!({"tracks":tracks}))}
        let (key,rev)=if let Some(id)=id{
            if c.execute("UPDATE smart_playlists SET name=?,rule=?,updated=?,revision=revision+1 WHERE id=? AND user_id=? AND revision=?",
                 params![name,json!(rule).to_string(),now,id,user.id,revision])?!=1 {
                return Err(ApiError::new(409,"SMART_LIST_CHANGED"))
            }
            (id,revision+1)
        }else{
            if c.query_row("SELECT COUNT(*) FROM smart_playlists WHERE user_id=?",[&user.id],|r|r.get::<_,usize>(0))?>=64{return Err(ApiError::limit())}
            let id=uuid::Uuid::new_v4().to_string();
            c.execute("INSERT INTO smart_playlists VALUES (?,?,?,?,1,?)",params![id,user.id,name,json!(rule).to_string(),now])?;
            (id,1)
        };
        Ok(json!({"id":key,"name":name,"rule":rule,"tracks":tracks,"revision":rev,"updated":now}))
    })).await
}
