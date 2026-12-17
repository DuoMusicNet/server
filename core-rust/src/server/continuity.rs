//! Optional paused-queue handoff for a browser using two verified origins.
//! The music server retains only IDs, current index and a position. It never
//! stores client-supplied artwork, playback URLs, metadata or credentials.
use super::{App, Backend, body, methods};
use crate::{
    auth::{User, digest},
    db::{now, one, transaction},
    error::{ApiError, Result},
};
use axum::{extract::Request, http::Method, response::Response};
use rusqlite::params;
use serde_json::{Value, json};

const KEEP: i64 = 7 * 86_400_000;
pub(super) async fn opted_in(state: &App, token: &str) -> Result<bool> {
    let hash = digest(token);
    state
        .store
        .call(move |c| {
            Ok(one(c, "SELECT 1 FROM browser_players WHERE digest=?", [hash])?.is_some())
        })
        .await
}
pub(super) async fn handle(
    state: &App,
    user: &User,
    token: &str,
    request: Request,
) -> Result<Response> {
    let Backend::Native(sources) = &state.backend else {
        return Err(ApiError::missing());
    };
    let denied = || ApiError::new(403, "QUEUE_CONTINUITY_DISABLED");
    if !user.access.online || request.headers().contains_key("authorization") {
        return Err(denied());
    }
    methods(request.method(), &["GET", "PUT", "DELETE"])?;
    let method = request.method().clone();
    let catalog = sources.live();
    let payload = if method == Method::PUT {
        let v = body(request, 32768).await?;
        let ids = v["ids"]
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 100)
            .ok_or_else(|| ApiError::invalid("Expected 1 to 100 track IDs."))?;
        let available = catalog.ids();
        for id in ids {
            let id = id.as_str().ok_or_else(ApiError::missing)?;
            user.access.check(id)?;
            let source = crate::library::reference(id)?;
            if !available.iter().any(|s| s == source) {
                return Err(ApiError::missing());
            }
        }
        let index = v["index"]
            .as_u64()
            .filter(|n| *n < ids.len() as u64)
            .ok_or_else(|| ApiError::invalid("Invalid queue index."))?;
        let position = v["position"]
            .as_f64()
            .filter(|n| (0.0..=604800.).contains(n))
            .ok_or_else(|| ApiError::invalid("Invalid position."))?;
        Some(json!({"ids":ids,"index":index,"position":position}).to_string())
    } else {
        None
    };
    let hash = digest(token);
    let read = method == Method::GET;
    let value=state.store.call(move|c|transaction(c,|c|{
        let ts=now();
        let data=one(c,"SELECT l.grant_id AS membership,p.device FROM browser_players p
            JOIN linked_sessions l ON l.digest=p.digest JOIN sessions s ON s.digest=p.digest
            WHERE p.digest=? AND s.expires_at>?",params![hash,ts])?.ok_or_else(denied)?;
        let grant=data["membership"].as_str().ok_or_else(denied)?;
        let device=data["device"].as_str().ok_or_else(denied)?;
        if read {
            return one(c,"SELECT body,updated FROM browser_queues WHERE grant_id=? AND device=? AND updated>?",params![grant,device,ts-KEEP]);
        }
        if let Some(payload)=payload {
            c.execute("INSERT OR REPLACE INTO browser_queues VALUES (?,?,?,?)",params![grant,device,ts,payload])?;
            c.execute("DELETE FROM browser_queues WHERE updated<=?",[ts-KEEP])?;
            c.execute("DELETE FROM browser_queues WHERE grant_id=? AND rowid IN (SELECT rowid FROM browser_queues WHERE grant_id=? ORDER BY updated DESC,rowid DESC LIMIT -1 OFFSET 10)",params![grant,grant])?;
        }else{
            c.execute("DELETE FROM browser_queues WHERE grant_id=? AND device=?",params![grant,device])?;
        }
        Ok(None)
    })).await?;
    if !read {
        return Ok(state.response(json!({"ok":true})));
    }
    let Some(row) = value else {
        return Ok(state.response(json!({"items":[]})));
    };
    let data: Value =
        serde_json::from_str(row["body"].as_str().ok_or_else(denied)?).map_err(|_| denied())?;
    let ids = data["ids"]
        .as_array()
        .ok_or_else(denied)?
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let records = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        catalog.resolve("tracks", &ids, &user.access, false),
    )
    .await
    .map_err(|_| ApiError::new(503, "SOURCE_UNAVAILABLE"))??;
    let mut tracks = Vec::new();
    for id in ids {
        tracks.push(records.get(id).ok_or_else(ApiError::missing)?);
    }
    // A grant can have been revoked while refreshing an external module.
    if !opted_in(state, token).await? {
        return Err(denied());
    }
    Ok(state.response(json!({"items":tracks,"index":data["index"],"position":data["position"],"updatedAt":row["updated"]})))
}
