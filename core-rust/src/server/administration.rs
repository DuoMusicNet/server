use super::{App, Backend, body, methods};
use crate::{
    auth::User,
    catalog::uploads::{self, Action},
    db::{self, one, rows},
    error::{ApiError, Result},
};
use axum::{
    Json,
    extract::Request,
    http::Method,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

pub(super) fn handles(path: &str) -> bool {
    matches!(
        path,
        "overview"
            | "listening"
            | "requests"
            | "plugins"
            | "metadata"
            | "operations"
            | "maintenance"
            | "stop-session"
            | "playback-policy"
            | "ai"
            | "ai/models"
            | "server"
            | "cache"
            | "folders"
            | "relocation"
            | "sources"
            | "remote"
            | "remote/test"
            | "remote/confirm"
    ) || path.starts_with("sources/")
        || path == "uploads"
        || path.starts_with("uploads/")
}

pub(super) async fn handle(
    state: &App,
    user: User,
    path: &str,
    request: Request,
) -> Result<Response> {
    manage(state, user, path, request, false).await
}

/// Both paths serve the same transient playback state with the same grants.
/// Older clients still use the original activity path.
pub(super) fn playback_sessions(path: &str) -> bool {
    matches!(path, "/api/v1/playback/sessions" | "/api/v1/activity")
}

/// A server's paired local administrator and a valid online owner grant
/// must agree. Knowing a server UUID, an account role or a URL is not enough.
pub(super) async fn dashboard(state: &App, mut request: Request) -> Result<Response> {
    let path = request.uri().path().to_owned();
    let user = state.auth.authenticate(request.headers()).await?;
    if playback_sessions(&path) && request.method() == Method::POST {
        let session = crate::auth::digest(&state.auth.session_token(request.headers()));
        let route = if state.auth.direct_origin.is_some() {
            "direct"
        } else if state.auth.relayed {
            "relay"
        } else {
            "local"
        };
        return Ok(Json(
            state
                .connect
                .report(&user, session, route, body(request, 8192).await?)
                .await?,
        )
        .into_response());
    }
    let owner = if user.role != "admin" {
        false
    } else if !user.access.online {
        !state.auth.relayed
    } else {
        let session = crate::auth::digest(&state.auth.session_token(request.headers()));
        let id = user.id.clone();
        state.store.call(move|c|Ok(one(c,"SELECT 1 FROM linked_sessions l
                JOIN local_grants g ON l.grant_id=g.id
                JOIN instance_link i ON i.singleton=1
                JOIN external_identities e ON e.issuer=i.issuer AND e.subject=g.subject AND e.user_id=i.owner
                WHERE l.digest=? AND i.owner=? AND i.state='active' AND g.role='owner'
                AND g.state='active' AND e.managed=0 AND l.expires_at>?",
                rusqlite::params![session,id,db::now()])?.is_some())).await?
    };
    if playback_sessions(&path) {
        methods(request.method(), &["GET"])?;
        return Ok(Json(state.connect.dashboard(&user.id, owner).await).into_response());
    }
    if !owner || !user.access.online {
        return Err(ApiError::new(403, "OWNER_REQUIRED"));
    }
    let action = path
        .strip_prefix("/api/v1/owner/")
        .ok_or_else(ApiError::missing)?;
    if !crate::relay::owner_action(request.method(), action) || request.uri().query().is_some() {
        return Err(ApiError::missing());
    }
    if matches!(action, "members" | "invitations" | "link/sync") || action.starts_with("members/") {
        *request.uri_mut() = format!("/api/v1/admin/{action}")
            .parse()
            .map_err(|_| ApiError::missing())?;
        return state
            .link
            .as_ref()
            .ok_or_else(ApiError::missing)?
            .admin(&user, request)
            .await;
    }
    manage(state, user, action, request, true).await
}
async fn manage(
    state: &App,
    user: User,
    path: &str,
    request: Request,
    owner_console: bool,
) -> Result<Response> {
    let Backend::Native(registry) = &state.backend else {
        return Err(ApiError::missing());
    };
    let method = request.method().clone();
    if path == "requests" {
        if user.access.online && !owner_console {
            return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
        }
        let reply = super::requests::handle(state, user, true, request).await?;
        if method == Method::POST {
            state.request_jobs.notify_one();
        }
        return Ok(Json(reply).into_response());
    }
    if matches!(path, "ai" | "ai/models") {
        if user.access.online && !owner_console {
            return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
        }
        return super::dj::handle(state, user, path, request).await;
    }
    if matches!(path, "operations" | "stop-session" | "maintenance") {
        if user.access.online && !owner_console {
            return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
        }
        if path == "maintenance" {
            methods(&method, &["GET", "POST"])?;
            let change = if method == Method::POST {
                Some(body(request, 1024).await?)
            } else {
                None
            };
            return Ok(Json(
                super::maintenance::handle(&state.store, user.username, change).await?,
            )
            .into_response());
        }
        if path == "stop-session" {
            methods(&method, &["POST"])?;
            let b = body(request, 2048).await?;
            let id = b["id"].as_str().ok_or_else(ApiError::missing)?;
            let connected = b["connectedAt"].as_i64().ok_or_else(ApiError::missing)?;
            let reason = b["reason"].as_str().unwrap_or_default().trim();
            if reason.chars().count() > 180 || reason.chars().any(char::is_control) {
                return Err(ApiError::invalid("Invalid reason."));
            }
            let target = state.connect.stop_playback(id, connected, reason).await?;
            state.store.call(move|c|{
                c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES (?,?, 'stop-playback',?)", rusqlite::params![db::now(),user.username,target])?;
                Ok(())
            }).await?;
            return Ok(Json(json!({"ok":true})).into_response());
        }
        methods(&method, &["GET"])?;
        let mut data = tokio::task::spawn_blocking(super::operations::metrics)
            .await
            .map_err(|_| ApiError::new(503, "STATS_UNAVAILABLE"))?;
        data["uptimeSeconds"] = json!(state.started.elapsed().as_secs());
        data["cache"] = registry.stats();
        let live = registry.live();
        data["scan"] = live.status(false, false);
        data["modules"] = live.module_health();
        data["incidents"] = state.store.call(super::operations::recent).await?;
        data["backups"]=state.store.call(|c|{
            Ok(one(c,"SELECT daily,attempted,finished,failure,(SELECT max(verified) FROM managed_snapshots) AS verified,
                (SELECT count(*) FROM managed_snapshots WHERE verified=0) AS invalid FROM maintenance WHERE id=1",[])?
                .unwrap_or(Value::Null))
        }).await?;
        data["events"] = Value::Array(
            state
                .store
                .call(|c| {
                    rows(
                        c,
                        "SELECT at,action FROM admin_events ORDER BY seq DESC LIMIT 10",
                        [],
                    )
                })
                .await?,
        );
        return Ok(Json(data).into_response());
    }
    if path == "listening" {
        if user.access.online && !owner_console {
            return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
        }
        methods(&method, &["GET"])?;
        return Ok(Json(state.store.call(|c| super::listening::owner(c)).await?).into_response());
    }
    if path == "playback-policy" {
        if user.access.online && !owner_console {
            return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
        }
        methods(&method, &["GET", "PUT"])?;
        let change = if method == Method::PUT {
            Some(body(request, 2048).await?)
        } else {
            None
        };
        return Ok(Json(state.connect.policy(owner_console, change).await?).into_response());
    }
    if path == "overview" {
        methods(&method, &["GET"])?;
        let mut data=state.store.call(|c|{
            let mut stats=one(c,"SELECT
                (SELECT count(*) FROM users u WHERE NOT EXISTS (SELECT 1 FROM external_identities i WHERE i.user_id=u.id AND managed=1)) AS localUsers,
                (SELECT count(*) FROM sessions WHERE expires_at>?1) AS sessions,
                (SELECT count(DISTINCT user_id) FROM sessions WHERE expires_at>?1) AS signedIn,
                (SELECT count(*) FROM local_grants WHERE role='member' AND state='active') AS members,
                (SELECT count(*) FROM local_grants WHERE role='member' AND state='pending' AND expires_at>?1) AS invitations",
                [db::now()])?.unwrap();
            stats["events"]=Value::Array(rows(c,"SELECT at,actor,action,target FROM admin_events ORDER BY seq DESC LIMIT 12",[])?);
            Ok(stats)
        }).await?;
        if user.access.online {
            data["events"] = json!([]);
        }
        data["connect"] = state.connect.activity().await;
        data["uptimeSeconds"] = json!(state.started.elapsed().as_secs());
        data["cache"] = registry.stats();
        data["scan"] = registry.live().status(false, false);
        data["publicUrl"] = json!(state.public_url);
        data["serverName"] = json!(state.server_name.current());
        data["nameOverridden"] = json!(state.server_name.custom.read().unwrap().is_some());
        data["remote"] = state.remote.status();
        data["serverId"] = json!(&*state.store.server_id);
        return Ok(Json(data).into_response());
    }
    if user.access.online && !owner_console {
        return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
    }
    if let Some(action) = uploads::action(&method, path) {
        let session = crate::auth::digest(&state.auth.session_token(request.headers()));
        let answer = match action {
            Action::Start => {
                registry
                    .start_upload(session, body(request, 2048).await?)
                    .await?
            }
            Action::Cancel(id) => registry.uploads.cancel(&session, id)?,
            Action::Chunk(id, offset) => {
                if request
                    .headers()
                    .get("content-type")
                    .is_none_or(|v| v != "application/octet-stream")
                {
                    return Err(ApiError::new(415, "INVALID_UPLOAD"));
                }
                let bytes = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    axum::body::to_bytes(request.into_body(), uploads::CHUNK_SIZE),
                )
                .await
                .map_err(|_| ApiError::new(408, "REQUEST_TIMEOUT"))?
                .map_err(|_| ApiError::new(413, "TOO_LARGE"))?;
                registry
                    .upload_chunk(session, id.to_owned(), offset, bytes)
                    .await?
            }
        };
        return Ok(Json(answer).into_response());
    }
    let data = match path {
        "scan" if owner_console => {
            let b = body(request, 1024).await?;
            let source = b["source"]
                .as_str()
                .filter(|v| crate::catalog::valid_source(v));
            if b.get("source").is_some() && source.is_none() {
                return Err(ApiError::invalid("Invalid source."));
            }
            registry.live().scan_status(true, false, source, None)
        }
        "server" => {
            methods(&method, &["PATCH"])?;
            let b = body(request, 2048).await?;
            let custom = match b.get("name") {
                Some(Value::Null) => None,
                Some(Value::String(name))
                    if !name.trim().is_empty()
                        && name.trim().chars().count() <= 80
                        && !name.chars().any(char::is_control) =>
                {
                    Some(name.trim().to_owned())
                }
                _ => return Err(ApiError::invalid("Invalid name.")),
            };
            let name = state.server_name.clone();
            state.store.call(move |c| {
                if b["current"] != name.current() {
                    return Err(ApiError::new(409, "SERVER_NAME_CHANGED"));
                }
                let display = custom.as_ref().unwrap_or(&name.configured);
                db::transaction(c, |c| {
                    if let Some(value) = &custom {
                        c.execute("INSERT OR REPLACE INTO metadata(key,value) VALUES ('server_name',?)",[value])?;
                    } else {
                        c.execute("DELETE FROM metadata WHERE key='server_name'",[])?;
                    }
                    c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES (?,?, 'rename',?)",
                        rusqlite::params![db::now(),user.username,display])?;
                    Ok(())
                })?;
                let reply = json!({"serverName":display, "nameOverridden":custom.is_some()});
                *name.custom.write().unwrap() = custom;
                Ok(reply)
            }).await?
        }
        "relocation" => {
            methods(&method, &["POST"])?;
            let session = crate::auth::digest(&state.auth.session_token(request.headers()));
            registry
                .relocate(session, user.username, body(request, 2048).await?)
                .await?
        }
        "folders" => {
            methods(&method, &["GET"])?;
            registry.folders().await?
        }
        "remote" | "remote/test" | "remote/confirm" => {
            state.remote.handle(state, user, path, request).await?
        }
        "cache" => {
            methods(&method, &["DELETE"])?;
            let b = body(request, 1024).await?;
            if b["confirm"] != state.store.server_id.as_ref() {
                return Err(ApiError::invalid("Confirm this server ID."));
            }
            registry.clear_cache().await?
        }
        "metadata" => {
            if user.access.online && !owner_console {
                return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
            }
            methods(&method, &["POST"])?;
            let b = body(request, 780000).await?;
            let edit = b["action"] == "save" || b["action"] == "reset";
            let result = registry.live().metadata(b).await?;
            if edit {
                state.store.call(move|c|{c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES (?,?, 'edit-metadata','')",
                    rusqlite::params![db::now(),user.username])?;Ok(())}).await?;
            }
            result
        }
        "plugins" => {
            methods(&method, &["GET", "POST"])?;
            if user.access.online && !owner_console {
                return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
            }
            let change = if method == Method::POST {
                Some(body(request, 8192).await?)
            } else {
                None
            };
            registry.plugins(user.username, change).await?
        }
        "sources" if method == Method::GET => registry.inventory(),
        "sources" => {
            methods(&method, &["POST"])?;
            let data = source_change(request, owner_console).await?;
            registry.change(user.username, method, None, data).await?
        }
        "sources/probe" if method == Method::POST => {
            let b = body(request, 8192).await?;
            if owner_console && (b.get("id").is_none() || b.get("token").is_some()) {
                return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
            }
            registry.probe(&b).await?
        }
        _ if path.starts_with("sources/") => {
            let id = path.trim_start_matches("sources/");
            if !crate::catalog::valid_source(id) {
                return Err(ApiError::missing());
            }
            if method != Method::POST || id != "reload" {
                methods(&method, &["PATCH", "DELETE"])?;
            }
            registry
                .change(
                    user.username,
                    method,
                    Some(id.into()),
                    source_change(request, owner_console).await?,
                )
                .await?
        }
        _ => return Err(ApiError::missing()),
    };
    Ok(Json(data).into_response())
}

async fn source_change(request: Request, owner_console: bool) -> Result<Value> {
    let b = body(request, 8192).await?;
    if owner_console
        && ["tokenFile", "musicDir", "allowEmpty", "confirmChanges"]
            .iter()
            .any(|name| b.get(*name).is_some())
    {
        return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
    }
    Ok(b)
}
