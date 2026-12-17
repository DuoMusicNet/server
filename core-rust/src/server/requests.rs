//! Server-local requests and optional module permissions. No identity or
//! message is included in module calls. Background submissions are durable
//! and explicitly consented to by the owner and the requester.
use super::{
    Access, ApiError, App, Backend, Method, Request, Result, Store, User, Value, auth, body, db,
    json, methods, one, rows, transaction,
};
use crate::{
    catalog::{Catalog, extensions::Endpoint},
    music_ref,
};
use futures_util::future::join_all;
use rusqlite::{Connection, params};
use std::{sync::Arc, time::Duration};

fn invalid() -> ApiError {
    ApiError::invalid("Invalid music request.")
}
fn conflict() -> ApiError {
    ApiError::new(409, "REQUEST_CHANGED")
}
fn forbidden() -> ApiError {
    ApiError::new(403, "FEATURE_DISABLED")
}
fn field<'a>(b: &'a Value, k: &str) -> &'a str {
    b[k].as_str().unwrap_or_default()
}
fn clean<'a>(b: &'a Value, k: &str) -> Result<&'a str> {
    let s = field(b, k).trim();
    if s.chars().count() > 280 || s.chars().any(|c| c.is_control() && c != '\n') {
        return Err(invalid());
    }
    Ok(s)
}
fn parse(raw: &Value) -> Result<Value> {
    serde_json::from_str(raw.as_str().ok_or_else(invalid)?).map_err(|_| invalid())
}
fn feature(rule: &Value, name: &str) -> bool {
    rule["permissions"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|p| p == name))
}
fn policy(c: &Connection, e: &Endpoint) -> Result<Value> {
    let mut rule = if let Some(mut item) = one(
        c,
        "SELECT revision,mode,permissions FROM music_rules WHERE source=? AND binding=?",
        [&e.id, &e.binding],
    )? {
        item["permissions"] = parse(&item["permissions"])?;
        item
    } else {
        json!({"revision":0,"mode":"manual","permissions":[]})
    };
    rule["id"] = json!(e.id);
    rule["name"] = json!(e.name);
    rule["module"] = json!(e.remote);
    Ok(rule)
}
fn sid(c: &Connection, user: &User, session: &str) -> Result<Option<String>> {
    let valid=one(c,"SELECT l.grant_id FROM sessions s LEFT JOIN linked_sessions l ON l.digest=s.digest
        WHERE s.digest=?1 AND s.user_id=?2 AND s.expires_at>?3 AND (l.digest IS NULL OR l.expires_at>?3)",
        params![session,user.id,db::now()])?.ok_or_else(ApiError::unauthenticated)?;
    Ok(valid["grant_id"].as_str().map(String::from))
}
fn find(endpoints: &[Endpoint], name: &str) -> Result<Endpoint> {
    endpoints
        .iter()
        .find(|e| e.id == name)
        .cloned()
        .ok_or_else(ApiError::missing)
}
async fn list(
    catalog: Arc<Catalog>,
    db: &Store,
    user: User,
    owner: bool,
    pulse: bool,
) -> Result<Value> {
    let endpoints = catalog.endpoints(&user.access);
    let status = if owner && !pulse {
        join_all(endpoints.iter().map(|e| catalog.extensions(e))).await
    } else {
        vec![]
    };
    db.call(move|c|{
        let mut sources=vec![];
        for (i,e) in endpoints.iter().enumerate(){
            let mut item=policy(c,e)?;
            if owner && !pulse{
                item["available"]=json!(status[i].is_ok());
                item["declared"]=json!(status[i].as_ref().ok());
            }
            sources.push(item)
        }
        let allowed=json!(endpoints.iter().map(|e|e.binding.clone()).collect::<Vec<_>>()).to_string();
        let unread=c.query_row("SELECT count(*) FROM music_requests WHERE user_id=?1 AND seen=0 AND binding IN (SELECT value FROM json_each(?2))
            AND (?3=0 OR (coalesce(json_extract(song,'$.explicit'),0)=0 AND lower(json_extract(song,'$.title')) NOT LIKE '%[explicit%'
               AND lower(json_extract(song,'$.title')) NOT LIKE '%(explicit%'))",params![user.id,allowed,user.access.clean_only],|r|r.get::<_,usize>(0))?;
        if pulse {return Ok(json!({"unread":unread}))}
        let mut items=vec![];
        let sql="SELECT r.id,r.source,r.kind,r.song,r.note,r.consent,r.status,r.reply,r.resource,r.issue,r.created,r.updated,
              r.revision,r.seen,r.send,r.acknowledged,CASE WHEN ?2 THEN coalesce(g.username,u.username) END AS requester
              FROM music_requests r JOIN users u ON u.id=r.user_id LEFT JOIN local_grants g ON g.id=r.grant_id WHERE (r.user_id=?1 OR ?2)
              AND r.binding IN (SELECT value FROM json_each(?3))
              ORDER BY r.status IN ('pending','approved','processing','failed') DESC,r.updated DESC LIMIT 300";
        for mut item in rows(c,sql,params![user.id,owner,allowed])?{
            item["song"]=parse(&item["song"])?;
            if !user.access.permitted_track(&item["song"]) {continue;}
            if item["resource"].is_string() && user.access.check(field(&item,"resource")).is_err(){item["resource"]=Value::Null;}
            for k in ["consent","seen","send","acknowledged"] { item[k]=json!(item[k]==1); }
            items.push(item)
        }
        Ok(json!({"sources":sources,"items":items,"unread":unread}))
    }).await
}
fn settings(
    c: &Connection,
    user: &User,
    b: &Value,
    e: &Endpoint,
    declared: &[&str],
) -> Result<Value> {
    if b["revision"] != policy(c, e)?["revision"] {
        return Err(conflict());
    }
    let mode = field(b, "mode");
    if !matches!(mode, "off" | "manual" | "automatic") {
        return Err(invalid());
    }
    let mut grants: Vec<&str> = vec![];
    for cap in b["permissions"]
        .as_array()
        .filter(|v| v.len() <= 5)
        .ok_or_else(invalid)?
    {
        let name = cap
            .as_str()
            .filter(|v| declared.contains(v))
            .ok_or_else(forbidden)?;
        if !grants.contains(&name) {
            grants.push(name)
        }
    }
    if mode == "automatic" && !grants.contains(&"requests") {
        return Err(forbidden());
    }
    let rev = b["revision"].as_i64().ok_or_else(invalid)? + 1;
    c.execute(
        "INSERT INTO music_rules VALUES(?1,?2,?3,?4,?5) ON CONFLICT(source) DO UPDATE SET
          binding=?2,revision=?3,mode=?4,permissions=?5",
        params![e.id, e.binding, rev, mode, json!(grants).to_string()],
    )?;
    if mode != "automatic" || !grants.contains(&"requests") {
        c.execute("UPDATE music_requests SET status='pending',issue='PERMISSIONS_CHANGED',send=0,seen=0,updated=?,revision=revision+1
              WHERE binding=? AND send=1",params![db::now(),e.binding])?;
    }
    audit(c, user, "request-policy", &e.id)?;
    policy(c, e)
}
fn audit(c: &Connection, user: &User, action: &str, id: &str) -> Result<()> {
    c.execute(
        "INSERT INTO admin_events(at,actor,action,target) VALUES (?,?,?,?)",
        params![db::now(), user.username, action, id],
    )?;
    Ok(())
}
fn create(
    c: &Connection,
    user: &User,
    grant: Option<String>,
    e: &Endpoint,
    b: &Value,
) -> Result<Value> {
    let rule = policy(c, e)?;
    if rule["mode"] == "off" {
        return Err(forbidden());
    }
    let kind = match field(b, "kind") {
        "" | "track" => "track",
        "album" => "album",
        _ => return Err(invalid()),
    };
    let song = music_ref::song(&b["song"])?;
    if !user.access.permitted_track(&song) {
        return Err(forbidden());
    }
    if field(&song, "artist").is_empty() {
        return Err(invalid());
    }
    let consent = b["consent"] == true && feature(&rule, "requests");
    let send = consent && rule["mode"] == "automatic";
    let status = if send { "approved" } else { "pending" };
    let at = db::now();
    if let Some(old)=one(c,"SELECT id,status,revision FROM music_requests WHERE user_id=? AND source=? AND kind=? AND song_key=?
        AND status IN('pending','approved','processing','failed')",params![user.id,e.id,kind,song["key"].as_str()])?{
        return Ok(old)
    }
    if c.query_row(
        "SELECT count(*) FROM music_requests WHERE user_id=?1 AND
        (created>?2 OR status IN('pending','approved','processing','failed'))",
        params![user.id, at - 86_400_000],
        |r| r.get::<_, i64>(0),
    )? >= 50
    {
        return Err(ApiError::new(429, "REQUEST_LIMIT"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    c.execute(
        "DELETE FROM music_requests WHERE status IN('cancelled','ready','rejected') AND updated<?",
        [at - 180 * 86_400_000_i64],
    )?;
    c.execute("INSERT INTO music_requests(id,user_id,grant_id,source,binding,kind,song_key,song,note,consent,status,created,updated,send)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12,?13)",params![id,user.id,grant,e.id,e.binding,kind,
         song["key"].as_str(),song.to_string(),clean(b,"note")?,consent,status,at,send])?;
    Ok(json!({"id":id,"status":status,"revision":1}))
}

fn update(
    c: &Connection,
    user: &User,
    owner: bool,
    b: &Value,
    endpoints: &[Endpoint],
    ready: Option<&Value>,
) -> Result<Value> {
    let id = field(b, "id");
    let row = one(
        c,
        "SELECT * FROM music_requests WHERE id=?1 AND (user_id=?2 OR ?3)",
        params![id, user.id, owner],
    )?
    .ok_or_else(ApiError::missing)?;
    let e = find(endpoints, field(&row, "source"))?;
    if e.binding != row["binding"] || !user.access.permitted_track(&parse(&row["song"])?) {
        return Err(ApiError::missing());
    }
    if row["revision"] != b["revision"] {
        return Err(conflict());
    }
    let rev = row["revision"].as_i64().ok_or_else(invalid)? + 1;
    let op = field(b, "action");
    let current = field(&row, "status");
    let active = matches!(current, "approved" | "processing" | "pending" | "failed");
    if !owner && op == "read" {
        c.execute("UPDATE music_requests SET seen=1 WHERE id=?", [id])?;
        return Ok(json!({"ok":true}));
    }
    if !active {
        return Err(conflict());
    }
    let mut resource = None;
    let mut send = false;
    let mut reply = "";
    let next = if owner {
        reply = clean(b, "reply")?;
        match op {
            "approve" if current == "pending" => "approved",
            "start" if row["send"] == 0 => "processing",
            "reject" => "rejected",
            "dispatch" if row["send"] == 0 => {
                let rule = policy(c, &e)?;
                if row["consent"] != 1 || !feature(&rule, "requests") || rule["mode"] == "off" {
                    return Err(forbidden());
                }
                send = true;
                "approved"
            }
            "ready" => {
                let item = ready.ok_or_else(invalid)?;
                let song = parse(&row["song"])?;
                let correct = if row["kind"] == "album" {
                    music_ref::fold(field(&song, "artist"))
                        == music_ref::fold(field(item, "artist"))
                        && music_ref::fold(field(&song, "title"))
                            == music_ref::fold(field(item, "title"))
                } else {
                    crate::catalog::matching::matches(&song, item)
                };
                let id = field(item, "id");
                if crate::library::reference(id)? != e.id
                    || row["kind"] != b["kind"]
                    || (!correct && b["confirmEdition"] != true)
                {
                    return Err(ApiError::new(409, "EDITION_REVIEW_REQUIRED"));
                }
                resource = Some(id);
                "ready"
            }
            _ => return Err(invalid()),
        }
    } else if op == "cancel"
        && matches!(current, "pending" | "approved" | "failed")
        && row["acknowledged"] == 0
        && row["next_try"].as_i64().unwrap_or(0) <= db::now()
    {
        "cancelled"
    } else {
        return Err(forbidden());
    };
    c.execute("UPDATE music_requests SET status=?,reply=?,resource=?,issue=NULL,seen=?,revision=revision+1,updated=?,send=?,attempts=0,next_try=0 WHERE id=?",
        params![next,reply,resource,!owner,db::now(),send,id])?;
    if owner {
        audit(c, user, &format!("request-{op}"), id)?;
    }
    Ok(json!({"id":id,"status":next,"revision":rev}))
}

pub(super) async fn handle(state: &App, user: User, owner: bool, req: Request) -> Result<Value> {
    let Backend::Native(registry) = &state.backend else {
        return Err(ApiError::missing());
    };
    methods(req.method(), &["GET", "POST"])?;
    if owner && user.role != "admin" {
        return Err(forbidden());
    }
    let catalog = registry.live();
    if req.method() == Method::GET {
        let pulse = req.uri().query() == Some("pulse=1");
        return list(catalog, &state.store, user, owner, pulse).await;
    }
    let session = auth::digest(&state.auth.session_token(req.headers()));
    let b = body(req, 8192).await?;
    let sources = catalog.endpoints(&user.access);
    let op = field(&b, "action");
    if owner && op == "policy" {
        let endpoint = find(&sources, field(&b, "source"))?;
        let capabilities = if b["permissions"].as_array().is_some_and(|s| !s.is_empty()) {
            catalog.extensions(&endpoint).await?
        } else {
            vec![]
        };
        return state
            .store
            .call(move |c| {
                transaction(c, |c| {
                    sid(c, &user, &session)?;
                    settings(c, &user, &b, &endpoint, &capabilities)
                })
            })
            .await;
    }
    let resolved = if owner && op == "ready" {
        let kind = match field(&b, "kind") {
            "album" => "albums",
            "track" => "tracks",
            _ => return Err(invalid()),
        };
        Some(
            catalog
                .detail(kind, field(&b, "resource"), &user.access)
                .await?,
        )
    } else {
        None
    };
    state
        .store
        .call(move |c| {
            transaction(c, |c| {
                let grant = sid(c, &user, &session)?;
                if !owner && b["action"] == "create" {
                    return create(c, &user, grant, &find(&sources, field(&b, "source"))?, &b);
                }
                update(c, &user, owner, &b, &sources, resolved.as_ref())
            })
        })
        .await
}

pub(super) async fn extension(state: &App, user: User, req: Request) -> Result<Value> {
    methods(req.method(), &["POST"])?;
    let Backend::Native(registry) = &state.backend else {
        return Err(ApiError::missing());
    };
    let catalog = registry.live();
    let b = body(req, 4096).await?;
    let op = field(&b, "action");
    if !matches!(
        op,
        "metadata" | "recommendations" | "imports" | "translation"
    ) {
        return Err(invalid());
    }
    let e = find(&catalog.endpoints(&user.access), field(&b, "source"))?;
    let endpoint = e.clone();
    let rule = state.store.call(move |c| policy(c, &endpoint)).await?;
    if !feature(&rule, op) {
        return Err(forbidden());
    }
    catalog.extension(&e, &user.access, op, &b).await
}

/// A lease protects a submission from concurrent workers. The same UUID is
/// reused after timeouts, including if the process exits between POST and ACK.
fn claim(c: &Connection, endpoints: &[Endpoint]) -> Result<Option<(Endpoint, Value)>> {
    let at = db::now();
    let Some(mut item)=one(c,"SELECT r.id,r.status,r.source,r.binding,r.kind,r.song,r.revision,r.consent,r.grant_id,r.attempts,r.acknowledged,
          g.state,g.access FROM music_requests r LEFT JOIN local_grants g ON g.id=r.grant_id
          WHERE r.send=1 AND r.next_try<=? ORDER BY r.next_try,r.created LIMIT 1",[at])? else{return Ok(None)};
    let id = field(&item, "id");
    let source = field(&item, "source");
    let song = parse(&item["song"])?;
    let allowed = item["grant_id"].is_null()
        || (item["state"] == "active"
            && serde_json::from_str::<Access>(field(&item, "access"))
                .is_ok_and(|a| a.allows(source) && a.permitted_track(&song)));
    if allowed
        && item["consent"] == 1
        && let Ok(e) = find(endpoints, source)
        && e.binding == item["binding"]
    {
        let rule = policy(c, &e)?;
        if rule["mode"] != "off" && feature(&rule, "requests") {
            c.execute(
                "UPDATE music_requests SET next_try=? WHERE id=?",
                params![at + 90_000, id],
            )?;
            item["song"] = song;
            return Ok(Some((e, item)));
        }
    }
    c.execute("UPDATE music_requests SET status='failed',send=0,issue='PERMISSIONS_CHANGED',updated=?,revision=revision+1,seen=0 WHERE id=?",params![at,id])?;
    Ok(None)
}
fn finish(c: &Connection, item: &Value, result: Result<Value>) -> Result<()> {
    let id = field(item, "id");
    let rev = item["revision"].as_i64().ok_or_else(invalid)?;
    let at = db::now();
    match result {
        Ok(v) => {
            let status = field(&v, "status");
            let running = status == "processing";
            c.execute("UPDATE music_requests SET send=?1,acknowledged=1,next_try=?2,attempts=0,issue=NULL,
                  resource=?3,updated=CASE WHEN status=?4 THEN updated ELSE ?5 END,
                  revision=revision+(status<>?4),seen=CASE WHEN status=?4 THEN seen ELSE 0 END,status=?4
                  WHERE id=?6 AND revision=?7 AND send=1",params![running,at+30_000,v["resource"].as_str(),status,at,id,rev])?;
        }
        Err(err) => {
            let tries = item["attempts"].as_i64().unwrap_or_default() + 1;
            let retry = tries < 7 && (err.status >= 500 || err.status == 429);
            if retry {
                c.execute("UPDATE music_requests SET attempts=?,next_try=? WHERE id=? AND revision=? AND send=1",
                    params![tries,at+5_000*(1_i64<<tries),id,rev])?;
            } else {
                let issue = if err.code == "EDITION_REVIEW_REQUIRED" {
                    "EDITION_REVIEW_REQUIRED"
                } else {
                    "MODULE_FAILED"
                };
                c.execute("UPDATE music_requests SET status='failed',issue=?,send=0,updated=?,revision=revision+1,seen=0 WHERE id=? AND revision=? AND send=1",
                    params![issue,at,id,rev])?;
            }
        }
    }
    Ok(())
}
async fn step(state: &App) -> Result<bool> {
    let Backend::Native(registry) = &state.backend else {
        return Ok(false);
    };
    let catalog = registry.live();
    let endpoints = catalog.endpoints(&Access::default());
    let Some((e, item)) = state
        .store
        .call(move |c| transaction(c, |c| claim(c, &endpoints)))
        .await?
    else {
        return Ok(false);
    };
    let reply = catalog
        .order(
            &e,
            field(&item, "id"),
            field(&item, "kind"),
            &item["song"],
            item["acknowledged"] == 1,
        )
        .await;
    state
        .store
        .call(move |c| transaction(c, |c| finish(c, &item, reply)))
        .await?;
    Ok(true)
}
pub(super) fn start(app: &Arc<App>) {
    let weak = Arc::downgrade(app);
    let wake = app.request_jobs.clone();
    tokio::spawn(async move {
        loop {
            let worked = if let Some(state) = weak.upgrade() {
                step(&state).await.unwrap_or(false)
            } else {
                break;
            };
            let wait = Duration::from_millis(if worked { 250 } else { 10_000 });
            let _ = tokio::time::timeout(wait, wake.notified()).await;
        }
    });
}
