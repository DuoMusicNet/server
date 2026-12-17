//! The local owner explicitly approves the address derived from the verified
//! directory binding. While enabled, serve one instance of the music router
//! on an authenticated outbound channel. No local TCP listener is proxied.
use super::{App, body, entry, methods};
use crate::{
    auth::{User, digest},
    db::{Store, now, one, transaction},
    error::{ApiError, Result},
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::Method,
    response::{IntoResponse, Response},
};
use hyper::{body::Incoming, server::conn::http2::Builder, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rusqlite::params;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

#[derive(Clone, PartialEq)]
struct Destination {
    origin: String,
    pin: String,
    prefer_direct: bool,
    direct_only: bool,
}
struct Progress {
    phase: &'static str,
    changed_at: i64,
    error: Option<String>,
    retry_at: Option<i64>,
}
impl Progress {
    fn new(phase: &'static str) -> Self {
        Self {
            phase,
            changed_at: now(),
            error: None,
            retry_at: None,
        }
    }
}
pub(super) struct Remote {
    config: watch::Sender<Option<Destination>>,
    progress: Mutex<Progress>,
    writer: tokio::sync::Mutex<()>,
}
fn denied() -> ApiError {
    ApiError::new(403, "LOCAL_OWNER_REQUIRED")
}
fn unavailable() -> ApiError {
    ApiError::new(503, "RELAY_DISCONNECTED")
}

impl Remote {
    pub async fn load(store: &Store, linked: bool) -> Result<Arc<Self>> {
        let selected = if linked {
            store
                .call(|c| {
                    let row = one(
                        c,
                        "SELECT r.endpoint,r.binding_hash,i.secret,
                            EXISTS(SELECT 1 FROM direct_only d WHERE d.singleton=r.singleton) AS direct_only,
                            COALESCE((SELECT prefer_direct FROM relay_preferences WHERE singleton=r.singleton),0) AS direct
                         FROM relay_settings r
                    JOIN instance_link i ON i.singleton=r.singleton WHERE i.state='active'",
                        [],
                    )?;
                    let Some(row) = row else { return Ok(None) };
                    let pin = digest(row["secret"].as_str().ok_or_else(denied)?);
                    if row["binding_hash"] != pin {
                        return Ok(None);
                    }
                    Ok(Some(Destination {
                        origin: row["endpoint"].as_str().ok_or_else(denied)?.into(),
                        pin,
                        prefer_direct: row["direct"] == 1,
                        direct_only: row["direct_only"]==1,
                    }))
                })
                .await?
        } else {
            None
        };
        let phase = if selected.as_ref().is_some_and(|d| d.direct_only) {
            "direct"
        } else if selected.is_some() {
            "connecting"
        } else {
            "disabled"
        };
        Ok(Arc::new(Self {
            config: watch::channel(selected).0,
            progress: Mutex::new(Progress::new(phase)),
            writer: tokio::sync::Mutex::new(()),
        }))
    }
    pub fn status(&self) -> Value {
        let config = self.config.borrow();
        let progress = self.progress.lock().unwrap();
        json!({"enabled":config.is_some(),"origin":config.as_ref().map(|d|&d.origin),
            "preferDirect":config.as_ref().is_some_and(|s|s.prefer_direct),"directOnly":config.as_ref().is_some_and(|s|s.direct_only),
            "phase":progress.phase,"changedAt":progress.changed_at,"error":progress.error,"retryAt":progress.retry_at})
    }
    pub fn prefer_direct(&self) -> bool {
        self.config
            .borrow()
            .as_ref()
            .is_some_and(|s| s.prefer_direct)
    }
    pub fn direct_zone(&self, id: &str) -> Option<String> {
        let current = self.config.borrow();
        let dest = current.as_ref().filter(|v| v.prefer_direct)?;
        let origin = url::Url::parse(&dest.origin).ok()?;
        if origin.scheme() != "https" {
            return None;
        }
        let (_, zone) = origin.host_str()?.split_once('.')?;
        Some(format!(
            "{}.{}",
            duomusic_protocol::direct::label(id, &dest.pin),
            zone
        ))
    }
    pub fn stop(&self) {
        self.config.send_replace(None);
        *self.progress.lock().unwrap() = Progress::new("disabled");
    }

    pub fn run(self: &Arc<Self>, app: &Arc<App>) {
        if app.link.is_none() {
            return;
        }
        let mut settings = self.config.subscribe();
        let service = Arc::downgrade(app);
        tokio::spawn(async move {
            let mut delay = 1;
            loop {
                let current = settings.borrow_and_update().clone();
                let Some(destination) = current.filter(|d| !d.direct_only) else {
                    if settings.changed().await.is_err() {
                        break;
                    }
                    delay = 1;
                    continue;
                };
                let Some(server) = service.upgrade() else {
                    break;
                };
                let status = &server.remote.progress;
                *status.lock().unwrap() = Progress::new("connecting");
                let started = tokio::time::Instant::now();
                let result = tokio::select! {
                    _=settings.changed()=>{delay=1;continue}
                    result=serve(server.clone(),&destination)=>result
                };
                if started.elapsed() >= Duration::from_secs(30) {
                    delay = 1;
                }
                if *settings.borrow() != Some(destination) {
                    continue;
                }
                let error = result
                    .err()
                    .map(|e| e.code)
                    .unwrap_or_else(|| "RELAY_DISCONNECTED".into());
                *status.lock().unwrap() = Progress {
                    error: Some(error),
                    retry_at: Some(now() + delay * 1000),
                    ..Progress::new("retrying")
                };
                drop(server);
                tokio::select! {
                    _=settings.changed()=>delay=1,
                    _=tokio::time::sleep(Duration::from_secs(delay as u64))=>delay=(delay*2).min(60)
                }
            }
        });
    }

    pub async fn handle(
        &self,
        state: &App,
        user: User,
        path: &str,
        request: Request,
    ) -> Result<Value> {
        if request.method() == Method::GET && path == "remote" {
            return Ok(self.status());
        }
        let method = request.method().clone();
        if matches!(path, "remote/test" | "remote/confirm") {
            methods(&method, &["POST"])?;
        } else {
            methods(&method, &["PUT", "DELETE"])?;
        }
        let data = body(request, 2048).await?;
        let link = state
            .link
            .as_ref()
            .ok_or_else(|| ApiError::new(409, "NOT_LINKED"))?;
        if matches!(path, "remote/test" | "remote/confirm") {
            let (mut info, _) = link.relay_info(&user.id).await?;
            if path == "remote/confirm" {
                let current = self.status();
                let site = data["network"]
                    .as_str()
                    .ok_or_else(|| ApiError::invalid("Choose a test network."))?
                    .to_owned();
                if data["confirm"] != state.store.server_id.as_ref()
                    || info["origin"] != data["origin"]
                    || current["origin"] != data["origin"]
                    || info["verified"] != true
                    || info["traffic"]["lastAudioAt"]
                        .as_i64()
                        .is_none_or(|v| v < now() - 900_000)
                {
                    return Err(ApiError::new(409, "RECENT_GATEWAY_AUDIO_REQUIRED"));
                }
                let endpoint = data["origin"].as_str().ok_or_else(denied)?.to_owned();
                if !matches!(site.as_str(), "mobile" | "other" | "local")
                    || (site != "local" && !endpoint.starts_with("https://"))
                {
                    return Err(ApiError::invalid("Choose the network actually used."));
                }
                state.store.call(move|c|{
                    let n=c.execute("INSERT OR REPLACE INTO relay_checks SELECT 1,?1,?2 FROM relay_settings r
                        JOIN instance_link i ON r.singleton=i.singleton WHERE i.owner=?3 AND i.state='active' AND r.endpoint=?4",
                        params![site,now(),user.id,endpoint])?;
                    if n!=1 {return Err(denied())}
                    Ok(())
                }).await?;
            }
            info["listeningTest"] = state
                .store
                .call(|c| {
                    Ok(one(c, "SELECT network,at FROM relay_checks", [])?.unwrap_or(Value::Null))
                })
                .await?;
            return Ok(info);
        }
        if data["confirm"] != state.store.server_id.as_ref() {
            return Err(ApiError::invalid("Confirm this server ID."));
        }
        let _lock = self
            .writer
            .try_lock()
            .map_err(|_| ApiError::new(409, "REMOTE_BUSY"))?;
        let destination = if method == Method::PUT {
            let (info, pin) = link.relay_info(&user.id).await?;
            if info["available"] != true {
                return Err(ApiError::new(409, "RELAY_NOT_CONFIGURED"));
            }
            let origin = info["origin"].as_str().ok_or_else(unavailable)?;
            if data["origin"] != origin {
                return Err(ApiError::new(409, "RELAY_ORIGIN_CHANGED"));
            }
            let prefer_direct = match data.get("preferDirect") {
                None => self.prefer_direct(),
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| ApiError::invalid("Expected a routing preference."))?,
            };
            if prefer_direct
                && link.hub.starts_with("https://")
                && !state.public_url.starts_with("https://")
                && !super::direct::configured()
            {
                return Err(ApiError::new(409, "DIRECT_HTTPS_REQUIRED"));
            }
            let direct_only = data["directOnly"] == true;
            if direct_only
                && (!prefer_direct
                    || !super::direct::configured()
                    || !origin.starts_with("https://"))
            {
                return Err(ApiError::new(409, "DIRECT_HTTPS_REQUIRED"));
            }
            Some(Destination {
                origin: origin.into(),
                pin,
                prefer_direct,
                direct_only,
            })
        } else {
            None
        };
        let remote = state.remote.clone();
        let store = state.store.clone();
        // Keep revocation operational even if the directory cannot be reached.
        // Couple publication to the SQLite transaction on client disconnects.
        store.call(move|c|{
            transaction(c,|c|{
                let link=one(c,"SELECT owner,secret FROM instance_link WHERE state='active'",[])?.ok_or_else(denied)?;
                if link["owner"]!=user.id{return Err(denied())}
                let action=if let Some(d)=&destination {
                    if digest(link["secret"].as_str().ok_or_else(denied)?)!=d.pin{return Err(denied())}
                    c.execute("INSERT OR REPLACE INTO relay_settings VALUES (1,?,?,?)",params![d.origin,d.pin,now()])?;
                    c.execute("INSERT OR REPLACE INTO relay_preferences VALUES (1,?)",[d.prefer_direct])?;
                    if d.direct_only {
                        c.execute("INSERT OR REPLACE INTO direct_only VALUES(1)",[])?;
                        c.execute("DELETE FROM sessions WHERE digest IN (SELECT digest FROM relay_sessions EXCEPT SELECT digest FROM direct_sessions)",[])?;
                        "direct_only"
                    }else{
                        c.execute("DELETE FROM direct_only",[])?;
                        "remote_on"
                    }
                }else{
                    c.execute("DELETE FROM relay_settings",[])?;
                    c.execute("DELETE FROM sessions WHERE digest IN (SELECT digest FROM relay_sessions)",[])?;
                    "remote_off"
                };
                c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES (?,?,?,'')",params![now(),user.username,action])?;
                Ok(())
            })?;
            if let Some(target)=destination {
                let phase=if target.direct_only{"direct"}else{"connecting"};
                remote.config.send_replace(Some(target));
                *remote.progress.lock().unwrap()=Progress::new(phase);
            }else{remote.stop();}
            Ok(())
        }).await?;
        Ok(self.status())
    }
}

async fn serve(server: Arc<App>, dest: &Destination) -> Result<()> {
    let link = server.link.as_ref().ok_or_else(denied)?;
    let response = link.open_relay(&dest.origin, &dest.pin).await?;
    let transport = response.upgrade().await.map_err(|_| unavailable())?;
    let mut scoped = (*server).clone();
    scoped.public_url = dest.origin.clone();
    scoped.private_art = true;
    scoped.auth = server.auth.for_relay(dest.origin.starts_with("https://"));
    scoped.connect = server.connect.for_relay(&dest.origin);
    let scoped = Arc::new(scoped);
    let app = service_fn(move |req: hyper::Request<Incoming>| {
        let local = scoped.clone();
        async move {
            let matches = local
                .remote
                .config
                .borrow()
                .as_ref()
                .is_some_and(|d| !d.direct_only && d.origin == local.public_url);
            let host = req.uri().authority().map(|v| v.as_str());
            let expected = local.public_url.split_once("://").unwrap().1;
            if !matches
                || host != Some(expected)
                || !crate::relay::permits(req.method(), req.uri().path())
            {
                return Ok::<Response, Infallible>(ApiError::missing().into_response());
            }
            // This handler can only address this server's own Axum application.
            let reply = entry(State(local.clone()), req.map(Body::new)).await;
            if reply.status().is_success() {
                let mut status = local.remote.progress.lock().unwrap();
                if status.phase != "connected" {
                    *status = Progress::new("connected");
                }
            }
            Ok(reply)
        }
    });
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .timer(TokioTimer::new())
        .max_concurrent_streams(crate::relay::MAX_STREAMS)
        .max_header_list_size(crate::relay::MAX_HEADERS)
        .max_send_buf_size(256 * 1024)
        .keep_alive_interval(Duration::from_secs(25))
        .keep_alive_timeout(Duration::from_secs(15))
        .enable_connect_protocol();
    builder
        .serve_connection(TokioIo::new(transport), app)
        .await
        .map_err(|_| unavailable())
}
