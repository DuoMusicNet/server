//! Listening activity remains on the selected music server. The public
//! directory never receives a profile, and users cannot request another ID.
use super::{
    ApiError, Method, Request, Result, Store, User, Value, body, db, json, methods, one, rows,
    transaction,
};
use rusqlite::{Connection, params};

const PERIOD: &str =
    " FROM listening_log WHERE user_id=?1 AND source IN(SELECT value FROM json_each(?2))
    AND updated>=?3 AND updated<?4
    AND (?5=0 OR (coalesce(json_extract(metadata,'$.explicit'),0)=0
       AND lower(json_extract(metadata,'$.title')) NOT LIKE '%[explicit%'
       AND lower(json_extract(metadata,'$.title')) NOT LIKE '%(explicit%')) ";

fn list(
    c: &Connection,
    args: [&dyn rusqlite::ToSql; 5],
    order: &str,
    limit: usize,
    include_meta: bool,
) -> Result<Vec<Value>> {
    let mut list = rows(
        c,
        &format!(
            "SELECT track AS id,COUNT(*) AS count,SUM(played_ms) AS playedMs,
        MAX(updated) AS last {} {PERIOD} GROUP BY track ORDER BY {order} LIMIT {limit}",
            if include_meta { ",metadata" } else { "" }
        ),
        args,
    )?;
    for item in &mut list {
        if let Some(text) = item["metadata"].as_str() {
            item["track"] =
                serde_json::from_str(text).map_err(|_| ApiError::new(500, "HISTORY_INVALID"))?;
            item.as_object_mut().unwrap().remove("metadata");
        }
    }
    Ok(list)
}

pub(super) fn owner(c: &Connection) -> Result<Value> {
    let data = rows(
        c,
        "SELECT coalesce(g.username,u.username) AS username,COUNT(*) AS plays,
        SUM(h.played_ms) AS playedMs,MAX(h.updated) AS last,h.metadata FROM listening_log h
        JOIN listening_settings p ON p.user_id=h.user_id AND p.enabled=1 AND p.share_owner=1
        JOIN users u ON u.id=h.user_id LEFT JOIN local_grants g ON g.id=h.grant_id
        WHERE h.updated>? GROUP BY h.user_id ORDER BY last DESC LIMIT 100",
        [db::now() - 30 * 86400000],
    )?;
    let items=data.into_iter().map(|row|{
        let track:Value=serde_json::from_str(row["metadata"].as_str().unwrap_or("{}")).unwrap_or_default();
        json!({"username":row["username"],"plays":row["plays"],"playedMs":row["playedMs"],"last":row["last"],
           "title":track["title"],"artist":track["artist"]})
    }).collect::<Vec<_>>();
    Ok(json!({"items":items}))
}
pub(super) async fn handle(
    store: &Store,
    user: User,
    mut sources: Vec<String>,
    request: Request,
) -> Result<Value> {
    methods(request.method(), &["GET", "PUT", "DELETE"])?;
    sources.retain(|id| user.access.allows(id));
    let sources = json!(sources).to_string();
    let uid = user.id;
    let method = request.method().clone();
    let query = request.uri().query().unwrap_or_default();
    let period = url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "period")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| "all".into());
    let permitted = matches!(period.as_str(), "all" | "week" | "month" | "year")
        || period
            .parse::<u16>()
            .is_ok_and(|y| (2000..=2100).contains(&y));
    if !permitted {
        return Err(ApiError::invalid("Unknown period."));
    }
    if method != Method::GET {
        let b = if method == Method::PUT {
            body(request, 1024).await?
        } else {
            Value::Null
        };
        return store.call(move|c|transaction(c,|c|{
            let now=db::now();
            let delete=method==Method::DELETE;
            if !delete{
                let enabled=b["enabled"].as_bool().ok_or_else(||ApiError::invalid("Missing enabled flag."))?;
                let share=enabled&&b["shareOwner"]==true;
                c.execute("INSERT INTO listening_settings VALUES(?,?,?,?) ON CONFLICT(user_id) DO UPDATE SET
                    enabled=excluded.enabled,share_owner=excluded.share_owner,
                    since=CASE WHEN enabled!=excluded.enabled THEN excluded.since ELSE since END",params![uid,enabled,share,if enabled{0}else{now}])?;
                if !enabled{c.execute("DELETE FROM listening_log WHERE user_id=?",[&uid])?;}
            }else{
                c.execute("INSERT INTO listening_settings(user_id,since) VALUES(?,?) ON CONFLICT(user_id) DO UPDATE SET since=excluded.since",params![uid,now])?;
                c.execute("DELETE FROM listening_log WHERE user_id=?",[&uid])?;
            }
            Ok(json!({"ok":true}))
        })).await;
    }
    store.call(move|c|{
        let prefs=one(c,"SELECT enabled,share_owner FROM listening_settings WHERE user_id=?",[&uid])?.unwrap_or_default();
        let now=db::now();
        let (start,end)=match period.as_str(){
            "week"=>(now-7*86400000,now+1),
            "month"=>(now-30*86400000,now+1),
            "year"=>(now-365*86400000,now+1),
            "all"=>(0,now+1),
            _=>c.query_row("SELECT unixepoch(?1||'-01-01')*1000,unixepoch(?1||'-01-01','+1 year')*1000",[&period],|r|Ok((r.get(0)?,r.get(1)?)))?,
        };
        let args:[&dyn rusqlite::ToSql;5]=[&uid,&sources,&start,&end,&user.access.clean_only];
        let totals=one(c,&format!("SELECT COUNT(*) AS plays,COUNT(DISTINCT track) AS tracks,
            COUNT(DISTINCT NULLIF(artist,'')) AS artists,COALESCE(SUM(played_ms),0) AS playedMs {PERIOD}"),args)?.unwrap_or_default();
        let recent=list(c,args,"last DESC,id",50,true)?;
        let top=list(c,args,"count DESC,playedMs DESC,last DESC,id",50,true)?;
        let artists=rows(c,&format!("SELECT artist,COUNT(*) AS plays,SUM(played_ms) AS playedMs {PERIOD} AND artist!=''
            GROUP BY artist ORDER BY plays DESC,playedMs DESC,artist LIMIT 15"),args)?;
        let albums=rows(c,&format!("SELECT album,artist,COUNT(*) AS plays,SUM(played_ms) AS playedMs {PERIOD} AND album!=''
            GROUP BY album,artist ORDER BY plays DESC,playedMs DESC,album LIMIT 15"),args)?;
        let bucket=if matches!(period.as_str(),"week"|"month"){"%Y-%m-%d"}else{"%Y-%m"};
        let days=rows(c,&format!("SELECT strftime('{bucket}',updated/1000,'unixepoch') AS date,
            COUNT(*) AS plays,SUM(played_ms) AS playedMs {PERIOD} GROUP BY date ORDER BY date DESC LIMIT 31"),args)?;
        let years=rows(c,"SELECT DISTINCT strftime('%Y',updated/1000,'unixepoch') AS year FROM listening_log
            WHERE user_id=?1 AND source IN(SELECT value FROM json_each(?2))
            AND (?3=0 OR (coalesce(json_extract(metadata,'$.explicit'),0)=0
                AND lower(json_extract(metadata,'$.title')) NOT LIKE '%[explicit%'
                AND lower(json_extract(metadata,'$.title')) NOT LIKE '%(explicit%'))
            ORDER BY year DESC LIMIT 20",params![uid,sources,user.access.clean_only])?;
        Ok(json!({"enabled":prefs["enabled"]!=0,"shareOwner":prefs["share_owner"]==1,
            "period":period,"totals":totals,"artists":artists,"albums":albums,"recent":recent,"top":top,"days":days,"years":years}))
    }).await
}

/// A user's explicit export. Omit the account, device, server, filenames,
/// stream links and artwork. Stable keyset pagination tolerates new plays.
pub(super) async fn events(
    store: &Store,
    user: User,
    mut sources: Vec<String>,
    request: Request,
) -> Result<Value> {
    sources.retain(|id| user.access.allows(id));
    let uid = user.id;
    let clean = user.access.clean_only;
    let invalid = || ApiError::invalid("Invalid history cursor or page size");
    let (mut before, mut last, mut limit) = (i64::MAX, String::new(), 250usize);
    for (k, v) in url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()) {
        match k.as_ref() {
            "cursor" => {
                let (stamp, key) = v.split_once('.').ok_or_else(invalid)?;
                before = stamp
                    .parse::<i64>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(invalid)?;
                last = uuid::Uuid::parse_str(key)
                    .map_err(|_| invalid())?
                    .to_string();
            }
            "limit" => {
                limit = v
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=500).contains(n))
                    .ok_or_else(invalid)?
            }
            _ => return Err(invalid()),
        }
    }
    store.call(move|c|{
        let mut items=rows(c,"SELECT play_id AS eventId,started AS startedAt,played_ms AS playedMs,
            artist,album,json_extract(metadata,'$.title') AS title,json_extract(metadata,'$.duration') AS duration
            FROM listening_log WHERE user_id=?1 AND source IN(SELECT value FROM json_each(?2))
            AND (started,play_id)<(?3,?4)
            AND (?5=0 OR (coalesce(json_extract(metadata,'$.explicit'),0)=0
                AND lower(json_extract(metadata,'$.title')) NOT LIKE '%[explicit%'
                AND lower(json_extract(metadata,'$.title')) NOT LIKE '%(explicit%'))
            ORDER BY started DESC,play_id DESC LIMIT ?6",
            params![uid,json!(sources).to_string(),before,last,clean,limit+1])?;
        let cursor=if items.len()>limit{
            items.truncate(limit);
            let final_item=&items[limit-1];
            Some(format!("{}.{}",final_item["startedAt"],final_item["eventId"].as_str().ok_or_else(invalid)?))
        }else{None};
        Ok(json!({"items":items,"cursor":cursor}))
    }).await
}
