mod administration;
mod collections;
mod continuity;
mod direct;
mod dj;
mod listening;
mod maintenance;
mod operations;
mod remote;
mod requests;
mod shared;
mod smart;
use crate::{
    auth::{self, Auth, User},
    binding::link::Link,
    bridge::Bridge,
    catalog::{Access, Registry},
    connect::Connect,
    db::{self, Store, one, rows, transaction},
    error::{ApiError, Result},
    library,
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{FromRequestParts, Request, State, ws::WebSocketUpgrade},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc};

#[derive(Clone)]
pub struct Config {
    pub listen: String,
    pub database: String,
    pub catalog_origin: Option<String>,
    pub server_name: String,
    pub public_url: String,
    pub secure_cookies: bool,
    pub trust_proxy: bool,
    pub connect_origins: Vec<String>,
}
impl Config {
    pub fn from_env() -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let public_url = std::env::var("PUBLIC_URL").unwrap_or_default();
        let public_url = if public_url.is_empty() {
            public_url
        } else {
            let u = url::Url::parse(&public_url)?;
            if !["http", "https"].contains(&u.scheme())
                || u.host_str().is_none()
                || !u.username().is_empty()
                || u.password().is_some()
                || u.path() != "/"
                || u.query().is_some()
                || u.fragment().is_some()
            {
                return Err(
                    "PUBLIC_URL must be an HTTP(S) origin without a path or credentials".into(),
                );
            }
            u.origin().ascii_serialization()
        };
        let host = std::env::var("HOST").unwrap_or("127.0.0.1".into());
        let port = std::env::var("PORT")
            .unwrap_or("3000".into())
            .parse::<u16>()?;
        if port == 0 {
            return Err("Invalid PORT".into());
        }
        Ok(Self {
            listen: std::env::var("CORE_LISTEN").unwrap_or(format!("{host}:{port}")),
            database: db::database_path(),
            catalog_origin: std::env::var("CATALOG_ORIGIN")
                .ok()
                .filter(|s| !s.is_empty()),
            server_name: std::env::var("SERVER_NAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "DuoMusic".into())
                .chars()
                .take(80)
                .collect(),
            connect_origins: std::env::var("ALLOWED_ORIGINS")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or(public_url.clone())
                .split(',')
                .filter(|v| !v.trim().is_empty())
                .map(|v| url::Url::parse(v.trim()).map(|u| u.origin().ascii_serialization()))
                .collect::<std::result::Result<Vec<_>, _>>()?,
            public_url,
            secure_cookies: std::env::var("SECURE_COOKIES").is_ok_and(|s| s == "true"),
            trust_proxy: std::env::var("TRUST_PROXY").is_ok_and(|s| s == "true"),
        })
    }
}
#[derive(Clone)]
enum Backend {
    Native(Arc<Registry>),
    Compatibility(Bridge),
}
/// Discovery, the directory heartbeat and an already-open relay see the same
/// name. Removing the override always returns to the operator's SERVER_NAME.
pub(crate) struct ServerName {
    configured: String,
    custom: std::sync::RwLock<Option<String>>,
}
impl ServerName {
    pub fn current(&self) -> String {
        self.custom
            .read()
            .unwrap()
            .as_ref()
            .unwrap_or(&self.configured)
            .clone()
    }
}
#[derive(Clone)]
struct App {
    failures: Arc<std::sync::atomic::AtomicU64>,
    started: std::time::Instant,
    remote: Arc<remote::Remote>,
    store: Store,
    auth: Auth,
    backend: Backend,
    server_name: Arc<ServerName>,
    private_art: bool,
    link: Option<Arc<Link>>,
    connect: Connect,
    dj: Arc<dj::Dj>,
    request_jobs: Arc<tokio::sync::Notify>,
    public_url: String,
}
pub async fn application(
    config: Config,
) -> std::result::Result<(Router, Connect), Box<dyn std::error::Error>> {
    let store = Store::open(&config.database)?;
    let mut auth = Auth::new(store.clone(), config.secure_cookies, config.trust_proxy)
        .map_err(|e| format!("Auth initialization: {}", e.code))?;
    let backend = match config.catalog_origin {
        Some(origin) => Backend::Compatibility(Bridge::new(origin)?),
        None => Backend::Native(
            Registry::open(&db::data_path(), store.clone())
                .await
                .map_err(|e| e.to_string())?,
        ),
    };
    let registry = match &backend {
        Backend::Native(c) => Some(c.clone()),
        Backend::Compatibility(_) => {
            if std::env::var("ACCOUNTS_ORIGIN").is_ok_and(|s| !s.is_empty()) {
                return Err("Accounts require the native catalog".into());
            }
            None
        }
    };
    let custom = store
        .call(|c| {
            Ok(
                one(c, "SELECT value FROM metadata WHERE key='server_name'", [])?
                    .and_then(|row| row["value"].as_str().map(String::from)),
            )
        })
        .await
        .map_err(|e| e.message)?;
    let server_name = Arc::new(ServerName {
        configured: config.server_name,
        custom: std::sync::RwLock::new(custom),
    });
    let link = Link::open(
        store.clone(),
        &config.public_url,
        server_name.clone(),
        registry,
    )
    .await?;
    let private = link.is_some();
    if private {
        auth.scope_cookie();
        auth.secure |= config.public_url.starts_with("https://");
    }
    let connect = Connect::new(&auth, config.connect_origins, config.public_url.clone());
    connect.load_rules().await.map_err(|e| e.message)?;
    let remote = remote::Remote::load(&store, private)
        .await
        .map_err(|e| e.message)?;
    let state = Arc::new(App {
        failures: Arc::default(),
        remote,
        started: std::time::Instant::now(),
        auth,
        store,
        backend,
        link,
        server_name,
        private_art: private || std::env::var("PRIVATE_ARTWORK").is_ok_and(|v| v == "true"),
        connect: connect.clone(),
        dj: Arc::new(dj::Dj::from_env()?),
        request_jobs: Arc::default(),
        public_url: config.public_url,
    });
    direct::serve(&state).await?;
    state.remote.run(&state);
    if let Backend::Native(registry) = &state.backend {
        maintenance::start(state.store.clone());
        operations::monitor(&state);
        requests::start(&state);
        registry.watch_modules(connect.clone());
        let mut changes = registry.changes();
        let peers = connect.clone();
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                peers.sources_changed().await;
            }
        });
    }
    Ok((Router::new().fallback(entry).with_state(state), connect))
}
async fn entry(State(state): State<Arc<App>>, request: Request) -> Response {
    let request_id = uuid::Uuid::new_v4().to_string();
    let native = matches!(state.backend, Backend::Native(_)) || is_native(request.uri().path());
    let mut response = match dispatch(state.clone(), request).await {
        Ok(r) => r,
        Err(mut e) => {
            if e.status >= 500 {
                eprintln!("Rust core {request_id}: {}", e.code);
            }
            let mut details = *e.details.take().unwrap_or_else(|| Box::new(json!({})));
            details["requestId"] = json!(request_id);
            e.details = Some(Box::new(details));
            e.into_response()
        }
    };
    if response.status().is_server_error() {
        state
            .failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let h = response.headers_mut();
    h.insert("x-request-id", request_id.parse().unwrap());
    h.insert("x-content-type-options", "nosniff".parse().unwrap());
    h.insert(
        "x-core-runtime",
        if native { "rust" } else { "rust-catalog" }
            .parse()
            .unwrap(),
    );
    for (k, v) in [
        ("cache-control", "private, no-store"),
        ("cdn-cache-control", "no-store"),
        ("cloudflare-cdn-cache-control", "no-store"),
    ] {
        if !h.contains_key(k) {
            h.insert(k, v.parse().unwrap());
        }
    }
    response
}
fn is_native(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/connect"
            | "/health"
            | "/api/v1"
            | "/api/v1/"
            | "/api/v1/auth/login"
            | "/api/v1/auth/logout"
            | "/api/v1/auth/me"
            | "/api/v1/auth/password"
            | "/api/v1/library"
            | "/api/v1/library/route-queue"
            | "/api/v1/library/playlists"
            | "/api/v1/library/import"
            | "/api/v1/following"
    ) || path.starts_with("/api/v1/admin/users")
        || path.starts_with("/api/v1/library/favorites/")
        || path.starts_with("/api/v1/library/playlists/")
        || path.starts_with("/api/v1/library/saved-albums/")
        || path.starts_with("/api/v1/library/saved-playlists/")
        || path.starts_with("/api/v1/following/")
}
pub(crate) fn methods(method: &Method, allowed: &[&str]) -> Result<()> {
    if allowed.contains(&method.as_str()) {
        return Ok(());
    }
    let mut e = ApiError::new(405, "METHOD_NOT_ALLOWED");
    e.details = Some(Box::new(json!({"allowed":allowed})));
    Err(e)
}
pub(crate) async fn body(request: Request, limit: usize) -> Result<Value> {
    let ct = request
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    if !ct.eq_ignore_ascii_case("application/json") {
        return Err(ApiError::invalid(
            "Content-Type: application/json is required.",
        ));
    }
    if request
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|n| n > limit)
    {
        return Err(ApiError::new(413, "TOO_LARGE"));
    }
    let b = tokio::time::timeout(
        std::time::Duration::from_secs(45),
        to_bytes(request.into_body(), limit),
    )
    .await
    .map_err(|_| ApiError::new(408, "REQUEST_TIMEOUT"))?
    .map_err(|_| ApiError::new(413, "TOO_LARGE"))?;
    let v: Value = serde_json::from_slice(&b)
        .map_err(|_| ApiError::invalid("Expected a valid JSON object."))?;
    if !v.is_object() {
        return Err(ApiError::invalid("Expected a valid JSON object."));
    }
    Ok(v)
}
impl App {
    async fn detail(&self, kind: &str, id: &str, token: &str, access: &Access) -> Result<Value> {
        access.check(id)?;
        match &self.backend {
            Backend::Native(catalog) => catalog.live().detail(kind, id, access).await,
            Backend::Compatibility(bridge) => {
                bridge
                    .json(&format!("/api/v1/catalog/{kind}/{}", encode(id)), token)
                    .await
            }
        }
    }
    fn response(&self, mut value: Value) -> Response {
        if !self.public_url.is_empty() {
            artwork_urls(&mut value, &self.public_url, false);
        }
        Json(value).into_response()
    }
}
pub(crate) fn decode(segment: &str) -> Result<String> {
    let b = segment.as_bytes();
    let mut i = 0;
    let mut out = vec![];
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() {
                return Err(ApiError::new(400, "INVALID_PATH"));
            }
            let h = |b: u8| (b as char).to_digit(16).map(|v| v as u8);
            out.push(
                h(b[i + 1])
                    .zip(h(b[i + 2]))
                    .map(|(a, b)| a * 16 + b)
                    .ok_or_else(|| ApiError::new(400, "INVALID_PATH"))?,
            );
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ApiError::new(400, "INVALID_PATH"))
}
/// A slow download can outlive a session or a membership. Recheck the
/// local session while forwarding bytes without a timer or a task per socket.
fn guard_audio(
    reply: &mut Response,
    store: Store,
    hash: String,
    started: std::time::Instant,
    permit: Option<crate::connect::StreamPermit>,
) -> Result<()> {
    use axum::body::Body;
    use futures_util::{StreamExt, stream};
    use std::{
        io,
        time::{Duration, Instant},
    };
    let access = reply
        .extensions_mut()
        .remove::<crate::catalog::StreamAccess>()
        .ok_or_else(ApiError::missing)?;
    let body = std::mem::take(reply.body_mut()).into_data_stream();
    let stream = stream::try_unfold(
        (body, started, store, hash, access, permit),
        |(mut input, mut checked, store, hash, access, permit)| async move {
            let disabled = || io::Error::new(io::ErrorKind::PermissionDenied, "Source disabled");
            if !access.active() || permit.as_ref().is_some_and(|s| !s.active()) {
                return Err(disabled());
            }
            let Some(data) = input.next().await else {
                return Ok::<_, io::Error>(None);
            };
            let bytes = data.map_err(io::Error::other)?;
            if checked.elapsed() >= Duration::from_secs(2) {
                let digest = hash.clone();
                let active =
                    store
                        .call(move |c| {
                            Ok(c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE digest=? AND expires_at>?)",
                    rusqlite::params![digest,db::now()],|row|row.get::<_,bool>(0))?)
                        })
                        .await
                        .unwrap_or(false);
                if !active {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Session expired",
                    ));
                }
                checked = Instant::now();
            }
            if !access.active() || permit.as_ref().is_some_and(|s| !s.active()) {
                return Err(disabled());
            }
            Ok(Some((bytes, (input, checked, store, hash, access, permit))))
        },
    );
    *reply.body_mut() = Body::from_stream(stream);
    Ok(())
}

async fn dispatch(state: Arc<App>, request: Request) -> Result<Response> {
    let path = request.uri().path().to_string();
    let method = request.method().clone();
    let headers = request.headers().clone();
    if !matches!(method, Method::GET | Method::HEAD)
        && headers.contains_key("origin")
        && !state.connect.browser_origin(&headers)
    {
        return Err(ApiError::new(403, "ORIGIN_FORBIDDEN"));
    }
    if !path.starts_with("/api/") && path != "/health" {
        return crate::entry::serve(&path, &method, &headers).await;
    }
    if path == "/api/v1/setup" {
        methods(&method, &["POST"])?;
        return Ok(
            state.response(crate::setup::claim(&state.auth, body(request, 4096).await?).await?)
        );
    }
    if path == "/api/v1/connect"
        && (headers
            .get("upgrade")
            .is_some_and(|s| s.as_bytes().eq_ignore_ascii_case(b"websocket"))
            || (state.auth.relayed && method == Method::CONNECT))
    {
        if request.uri().query().is_some() {
            return Err(ApiError::missing());
        }
        let (mut parts, _) = request.into_parts();
        let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &())
            .await
            .map_err(|_| ApiError::new(400, "INVALID_WEBSOCKET"))?;
        return state.connect.upgrade(&state.auth, headers, upgrade).await;
    }
    if path == "/api/v1/connect" {
        return Err(ApiError::new(426, "WEBSOCKET_REQUIRED"));
    }
    if path == "/api/v1/dj" && matches!(state.backend, Backend::Native(_)) {
        let user = state.auth.authenticate(&headers).await?;
        return dj::handle(&state, user, "dj", request).await;
    }
    if matches!(
        path.as_str(),
        "/api/v1/library/requests" | "/api/v1/library/extensions"
    ) && matches!(state.backend, Backend::Native(_))
    {
        let user = state.auth.authenticate(&headers).await?;
        if path.ends_with("/extensions") {
            return Ok(state.response(requests::extension(&state, user, request).await?));
        }
        let reply = requests::handle(&state, user, false, request).await?;
        if method == Method::POST {
            state.request_jobs.notify_one();
        }
        return Ok(Json(reply).into_response());
    }
    if path == "/api/v1/catalog/resolve"
        && let Backend::Native(registry) = &state.backend
    {
        methods(&method, &["POST"])?;
        let user = state.auth.authenticate(&headers).await?;
        let data = body(request, 192 * 1024).await?;
        let result = registry.live().match_tracks(&user, &data).await?;
        return Ok(state.response(result));
    }
    if (path == "/api/v1/library/shared" || path.starts_with("/api/v1/library/shared/"))
        && let Backend::Native(registry) = &state.backend
    {
        let user = state.auth.authenticate(&headers).await?;
        let session = auth::digest(&state.auth.session_token(&headers));
        let access = user.access.clone();
        let mut result =
            shared::handle(&state, user, session, registry.live().ids(), request).await?;
        access.clean_results(&mut result);
        return Ok(Json(result).into_response());
    }
    if (path == "/api/v1/library/smart" || path.starts_with("/api/v1/library/smart/"))
        && let Backend::Native(registry) = &state.backend
    {
        let user = state.auth.authenticate(&headers).await?;
        return Ok(
            Json(smart::handle(&state.store, user, registry.live().ids(), request).await?)
                .into_response(),
        );
    }
    if path == "/api/v1/library/discovery"
        && let Backend::Native(registry) = &state.backend
    {
        methods(&method, &["GET"])?;
        let user = state.auth.authenticate(&headers).await?;
        let result = registry
            .live()
            .discovery(
                &state.store,
                user,
                request.uri().query().unwrap_or_default(),
            )
            .await?;
        return Ok(state.response(result));
    }
    if path == "/api/v1/library/organize" && matches!(state.backend, Backend::Native(_)) {
        let user = state.auth.authenticate(&headers).await?;
        return Ok(state.response(collections::handle(&state, user, request).await?));
    }
    if path == "/api/v1/library/listening/events"
        && let Backend::Native(registry) = &state.backend
    {
        methods(&method, &["GET"])?;
        let user = state.auth.authenticate(&headers).await?;
        return Ok(Json(
            listening::events(&state.store, user, registry.live().ids(), request).await?,
        )
        .into_response());
    }
    if path == "/api/v1/library/listening"
        && let Backend::Native(registry) = &state.backend
    {
        let user = state.auth.authenticate(&headers).await?;
        return Ok(Json(
            listening::handle(&state.store, user, registry.live().ids(), request).await?,
        )
        .into_response());
    }
    if path == "/api/v1/playback/resume"
        && let Backend::Native(registry) = &state.backend
    {
        methods(&method, &["GET"])?;
        let user = state.auth.authenticate(&headers).await?;
        // Keep artwork paths relative even when PUBLIC_URL advertises a different route.
        return Ok(Json(
            state
                .connect
                .resume(
                    &user,
                    auth::digest(&state.auth.session_token(&headers)),
                    &registry.live().ids(),
                )
                .await?,
        )
        .into_response());
    }
    if path == "/api/v1/playback/output" {
        methods(&method, &["POST"])?;
        let user = state.auth.authenticate(&headers).await?;
        let session = auth::digest(&state.auth.session_token(&headers));
        return Ok(state.response(
            state
                .connect
                .output(&user, session, body(request, 8192).await?)
                .await?,
        ));
    }
    if administration::playback_sessions(&path) || path.starts_with("/api/v1/owner/") {
        return administration::dashboard(&state, request).await;
    }
    if path == "/api/v1/auth/exchange"
        || path.starts_with("/api/v1/admin/link")
        || path == "/api/v1/admin/invitations"
        || path == "/api/v1/admin/members"
        || path.starts_with("/api/v1/admin/members/")
    {
        let link = state.link.as_ref().ok_or_else(ApiError::missing)?;
        if path == "/api/v1/auth/exchange" {
            return link
                .exchange(&state.auth, &state.connect, request, &state.public_url)
                .await;
        }
        let user = state.auth.authenticate(&headers).await?;
        let result = link.admin(&user, request).await?;
        if method == Method::DELETE && path == "/api/v1/admin/link" {
            state.remote.stop();
        }
        return Ok(result);
    }
    if let Some(action) = path.strip_prefix("/api/v1/admin/")
        && administration::handles(action)
    {
        let user = state.auth.authenticate(&headers).await?;
        if user.role != "admin" {
            return Err(ApiError::new(403, "ADMIN_REQUIRED"));
        }
        return administration::handle(&state, user, action, request).await;
    }
    if !is_native(&path) {
        match &state.backend {
            Backend::Compatibility(bridge) => return bridge.proxy(request).await,
            Backend::Native(catalog) => {
                if matches!(
                    path.as_str(),
                    "/api/v1/openapi.json" | "/api/v1/modules/openapi.json"
                ) {
                    methods(&method, &["GET"])?;
                    let doc = if path.contains("/modules/") {
                        include_str!("../../docs/module-openapi.json")
                    } else {
                        include_str!("../../docs/openapi.json")
                    };
                    return Ok(([("content-type", "application/json; charset=utf-8")], doc)
                        .into_response());
                }
                let public_art = path.starts_with("/api/v1/catalog/artwork/") && !state.private_art;
                let user = if public_art {
                    None
                } else {
                    Some(state.auth.authenticate(&headers).await?)
                };
                let audio = method == Method::GET && path.starts_with("/api/v1/audio/");
                let output = if audio
                    && !crate::catalog::downloads::requested(request.uri().query())?
                {
                    let query =
                        url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                            .filter(|(k, _)| k == "output")
                            .map(|(_, v)| v.into_owned())
                            .collect::<Vec<_>>();
                    if query.len() > 1 {
                        return Err(ApiError::invalid("Duplicate playback output."));
                    }
                    let id = query.into_iter().next();
                    let track = decode(&path["/api/v1/audio/".len()..])?;
                    let listener = user.as_ref().ok_or_else(ApiError::unauthenticated)?;
                    listener.access.check(&track)?;
                    let hash = auth::digest(&state.auth.session_token(&headers));
                    // Acquire before asking a module to prepare media. A denied
                    // output must not enqueue work on an external source.
                    Some(
                        state
                            .connect
                            .stream_output(listener, &hash, id.as_deref(), &track)
                            .await?,
                    )
                } else {
                    None
                };
                let started = std::time::Instant::now();
                let mut reply = catalog
                    .live()
                    .handle(request, user.as_ref(), &state.store, &state.public_url)
                    .await?;
                if audio && matches!(reply.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
                    let hash = auth::digest(&state.auth.session_token(&headers));
                    if output.as_ref().is_some_and(|permit| !permit.active()) {
                        return Err(ApiError::new(409, "OUTPUT_EXPIRED"));
                    }
                    guard_audio(&mut reply, state.store.clone(), hash, started, output)?;
                }
                return Ok(reply);
            }
        }
    }
    if path == "/health" {
        methods(&method, &["GET"])?;
        state
            .store
            .call(|c| {
                c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?;
                Ok(())
            })
            .await?;
        let mut health = json!({"status":"ok","apiVersion":1,"service":"music"});
        match &state.backend {
            Backend::Compatibility(bridge) => {
                bridge.json("/health", "").await?;
            }
            Backend::Native(catalog) => {
                let status = catalog.live().status(false, false);
                health["scanning"] = status["scanning"].clone();
                if !state.private_art {
                    health["catalog"] = status["lastScan"].clone();
                }
            }
        }
        return Ok(state.response(health));
    }
    if path == "/api/v1" || path == "/api/v1/" {
        methods(&method, &["GET"])?;
        let mut discovery = match &state.backend {
            Backend::Compatibility(bridge) => {
                let mut info = bridge.json("/api/v1", "").await?;
                info["version"] = json!(env!("CARGO_PKG_VERSION"));
                info["runtime"] = json!({"core":"rust","catalog":"node"});
                info
            }
            Backend::Native(catalog) => catalog.live().info(&state.public_url, state.private_art),
        };
        discovery["buildId"] = json!(env!("DOUBLEMUSIC_BUILD_ID"));
        discovery["serverId"] = json!(&*state.store.server_id);
        discovery["serverName"] = json!(state.server_name.current());
        discovery["needsSetup"] = json!(
            state
                .store
                .call(|c| Ok(one(c, "SELECT 1 FROM users LIMIT 1", [])?.is_none()))
                .await?
        );
        discovery["capabilities"]["webClient"] = json!(false);
        discovery["capabilities"]["adminPortal"] =
            json!(crate::entry::HAS_UI && !state.auth.relayed);
        discovery["capabilities"]["adminApi"] = json!(!state.auth.relayed);
        let managed = state.auth.direct_origin.is_some();
        discovery["capabilities"]["managedDirect"] = json!(managed);
        discovery["capabilities"]["localNetwork"] =
            json!(managed && state.public_url.starts_with("https://lan-"));
        discovery["capabilities"]["routeMove"] = json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["directPlayer"] = json!(managed && state.link.is_some());
        discovery["capabilities"]["liveActivity"] = json!(true);
        discovery["capabilities"]["playbackSessions"] = json!(true);
        discovery["capabilities"]["djLua"] = json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["playbackPolicy"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["playbackResume"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["smartPlaylists"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["listeningHistory"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["inviteLinks"] = json!(state.link.is_some());
        discovery["capabilities"]["collaborativeLists"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["metadataEditor"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["pluginCatalog"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["maintenance"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["operations"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["jam"] = json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["ownerConsole"] = json!(state.link.is_some());
        discovery["capabilities"]["directNode"] = json!(direct::configured());
        discovery["capabilities"]["relayed"] = json!(state.auth.relayed && !managed);
        discovery["capabilities"]["preferDirect"] = json!(managed || state.remote.prefer_direct());
        discovery["capabilities"]["liveSources"] =
            json!(matches!(state.backend, Backend::Native(_)));
        discovery["capabilities"]["onlineAccounts"] = json!(state.link.is_some());
        if let Some(link) = &state.link {
            discovery["accounts"] =
                json!({"origin":link.hub,"webOrigin":link.web,"linked":link.linked().await});
        }
        let mut reply = state.response(discovery);
        // Only public discovery is readable by this installation's own
        // directory. The cross-origin probe deliberately carries no cookies.
        if (!state.auth.relayed || managed)
            && state.remote.prefer_direct()
            && let Some(link) = &state.link
            && let Some(origin) = headers.get("origin")
            && (origin == link.hub.as_str() || origin == link.web.as_str())
            && !headers.contains_key("authorization")
            && !headers.contains_key("cookie")
        {
            reply
                .headers_mut()
                .insert("access-control-allow-origin", origin.clone());
            reply
                .headers_mut()
                .insert("vary", "Origin".parse().unwrap());
        }
        return Ok(reply);
    }
    if path == "/api/v1/auth/login" {
        methods(&method, &["POST"])?;
        let b = body(request, 4096).await?;
        let cookie = b["transport"] != "bearer";
        let (mut result, token) = state.auth.login(b).await?;
        result["serverId"] = json!(&*state.store.server_id);
        result["session"]["method"] = json!("direct");
        if let Some(uid) = result["user"]["id"].as_str() {
            result["playbackMode"] = json!(state.connect.playback_mode(uid).await);
            result["playbackResume"] = json!(matches!(state.backend, Backend::Native(_)));
        }
        let expires = result["session"]["expiresAt"].as_i64().unwrap();
        let mut res = state.response(result);
        if cookie {
            res.headers_mut().insert(
                "set-cookie",
                state
                    .auth
                    .cookie(&headers, &token, expires)
                    .parse()
                    .unwrap(),
            );
        }
        return Ok(res);
    }
    if path == "/api/v1/auth/logout" {
        methods(&method, &["POST"])?;
        let session = auth::digest(&state.auth.session_token(&headers));
        let mut res = state.response(state.auth.logout(&headers).await?);
        state.connect.release_session(&session).await;
        res.headers_mut().insert(
            "set-cookie",
            state.auth.cookie(&headers, "", 0).parse().unwrap(),
        );
        return Ok(res);
    }
    let user = state.auth.authenticate(&headers).await?;
    let id = user.id.clone();
    let token = state.auth.session_token(&headers);
    if path == "/api/v1/auth/me" {
        methods(&method, &["GET"])?;
        let mut result = json!({"user":user.public(),"session":{"expiresAt":user.expires_at,"method":if user.access.online{"online"}else{"direct"}},"access":user.access,"serverId":&*state.store.server_id});
        result["playbackMode"] = json!(state.connect.playback_mode(&id).await);
        result["playbackResume"] = json!(matches!(state.backend, Backend::Native(_)));
        if user.access.online && continuity::opted_in(&state, &token).await? {
            result["session"]["rememberQueue"] = json!(true);
        }
        return Ok(state.response(result));
    }
    if path == "/api/v1/library/route-queue" {
        return continuity::handle(&state, &user, &token, request).await;
    }
    if path == "/api/v1/auth/password" {
        if user.access.online {
            return Err(ApiError::new(409, "USE_ACCOUNTS_SERVICE"));
        }
        methods(&method, &["PUT"])?;
        let b = body(request, 4096).await?;
        let mut res = state.response(state.auth.password(user, b).await?);
        res.headers_mut().insert(
            "set-cookie",
            state.auth.cookie(&headers, "", 0).parse().unwrap(),
        );
        return Ok(res);
    }
    if path == "/api/v1/admin/users" || path.starts_with("/api/v1/admin/users/") {
        if user.access.online {
            return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
        }
        return admin(state, user, request).await;
    }
    if path == "/api/v1/library" {
        methods(&method, &["GET"])?;
        let params: HashMap<String, String> =
            url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                .into_owned()
                .collect();
        if params
            .get("rev")
            .is_some_and(|v| v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(ApiError::invalid("rev must be a nonnegative integer."));
        }
        let client_etag = headers.get("if-none-match").and_then(|v| v.to_str().ok());
        let client_rev = params.get("rev").and_then(|v| v.parse::<i64>().ok());
        let mut known = client_rev.or_else(|| {
            let mut pieces = client_etag?.strip_prefix('"')?.split(':');
            if pieces.next()? != id {
                return None;
            }
            pieces.next()?.parse().ok()
        });
        loop {
            let owner = id.clone();
            let access = user.access.clone();
            let mut data = state
                .store
                .call(move |c| {
                    let tx = c.transaction()?;
                    let data = library::library(&tx, &owner, &access, known)?;
                    tx.commit()?;
                    Ok(data)
                })
                .await?;
            let partial = data.get("favorites").is_none();
            let saved = data["savedPlaylists"].as_array_mut().unwrap();
            let has_saved = !saved.is_empty();
            if has_saved {
                let ids = saved
                    .iter()
                    .filter_map(|p| p["id"].as_str())
                    .collect::<Vec<_>>();
                let mut summaries = match &state.backend {
                    Backend::Native(catalog) => {
                        catalog
                            .live()
                            .resolve("playlists", &ids, &user.access, partial)
                            .await?
                    }
                    Backend::Compatibility(_) => {
                        let mut out = HashMap::new();
                        for batch in ids.chunks(8) {
                            let results = futures_util::future::join_all(
                                batch
                                    .iter()
                                    .map(|id| state.detail("playlists", id, &token, &user.access)),
                            )
                            .await;
                            for (id, v) in batch.iter().zip(results) {
                                if let Ok(mut v) = v {
                                    if let Some(tracks) =
                                        v.as_object_mut().and_then(|o| o.remove("tracks"))
                                    {
                                        v["trackCount"] =
                                            json!(tracks.as_array().map_or(0, Vec::len));
                                    }
                                    out.insert((*id).to_owned(), v);
                                }
                            }
                        }
                        out
                    }
                };
                for p in saved {
                    if let Some(Value::Object(row)) =
                        p["id"].as_str().and_then(|id| summaries.remove(id))
                    {
                        p.as_object_mut().unwrap().extend(row);
                        p["available"] = json!(true);
                    } else {
                        p["available"] = json!(false);
                    }
                }
            }
            artwork_urls(&mut data, &state.public_url, true);
            let catalog_rev = format!("{:x}", Sha256::digest(data["savedPlaylists"].to_string()))
                [..16]
                .to_string();
            let etag = format!("\"{}:{}:{}\"", user.id, data["rev"], catalog_rev);
            let unchanged = client_etag
                .is_some_and(|values| values.split(',').any(|v| v.trim() == etag))
                || (client_rev == data["rev"].as_i64()
                    && (!has_saved || params.get("catalogRev") == Some(&catalog_rev)));
            if partial && !unchanged {
                // A catalog changed without a change to the user's own revision.
                known = None;
                continue;
            }
            data["catalogRev"] = json!(catalog_rev);
            let mut res = if unchanged {
                StatusCode::NOT_MODIFIED.into_response()
            } else {
                state.response(data)
            };
            res.headers_mut().insert("etag", etag.parse().unwrap());
            return Ok(res);
        }
    }
    if path == "/api/v1/library/import" {
        methods(&method, &["POST"])?;
        let mut b = body(request, 5 * 1024 * 1024).await?;
        let key = library::ImportKey::parse(&b)?;
        let check = key.clone();
        let owner = id.clone();
        if let Some(previous) = state.store.call(move |c| check.find(c, &owner)).await? {
            return Ok(state.response(previous));
        }
        canonical_import(&state, &token, &user.access, &mut b).await?;
        return Ok(state.response(
            state
                .store
                .call(move |c| library::import_library(c, &id, b, key))
                .await?,
        ));
    }
    if path == "/api/v1/library/playlists" {
        methods(&method, &["POST"])?;
        let mut b = body(request, 5 * 1024 * 1024).await?;
        let creation = library::Creation::parse(&id, &b, &user.access)?;
        let mut data = if let Some(check) = creation.clone() {
            let owner = id.clone();
            state.store.call(move |c| check.find(c, &owner)).await?
        } else {
            None
        };
        if data.is_none() {
            canonical_playlist(&state, &token, &user.access, &mut b).await?;
            data = Some(
                state
                    .store
                    .call(move |c| library::create_playlist(c, &id, b, creation))
                    .await?,
            );
        }
        let mut data = data.unwrap();
        user.access.filter_library(&mut data);
        let mut res = state.response(data);
        *res.status_mut() = StatusCode::CREATED;
        return Ok(res);
    }
    if let Some(encoded) = path
        .strip_prefix("/api/v1/library/favorites/")
        .filter(|s| !s.is_empty() && !s.contains('/'))
    {
        methods(&method, &["PUT", "DELETE"])?;
        let target = decode(encoded)?;
        user.access.check(&target)?;
        let delete = method == Method::DELETE;
        let b = if delete {
            json!({})
        } else {
            let mut b = body(request, 256 * 1024).await?;
            if b["track"]["id"] != target {
                return Err(ApiError::invalid("track.id must match the route."));
            }
            b["track"] = canonical_track(&state, &token, &user.access, &b["track"]).await?;
            b
        };
        return Ok(state.response(
            state
                .store
                .call(move |c| library::favorite(c, &id, &target, b, delete))
                .await?,
        ));
    }
    if let Some(rest) = path.strip_prefix("/api/v1/library/playlists/") {
        let parts: Vec<_> = rest.split('/').collect();
        let p = parts[0].to_string();
        if p.len() < 2
            || p.len() > 64
            || !p.starts_with('u')
            || !p
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || parts.len() > 3
        {
            return Err(ApiError::missing());
        }
        let action = parts.get(1).copied().unwrap_or("").to_string();
        let track = parts.get(2).map(|s| decode(s)).transpose()?;
        match (action.as_str(), track.is_some()) {
            ("", false) => methods(&method, &["GET", "PATCH", "DELETE"])?,
            ("tracks", false) => methods(&method, &["POST"])?,
            ("tracks", true) => methods(&method, &["DELETE"])?,
            ("order", false) => methods(&method, &["PUT"])?,
            _ => return Err(ApiError::missing()),
        }
        let mut b = if method == Method::GET || method == Method::DELETE {
            json!({})
        } else {
            let limit = if action == "tracks" {
                5 * 1024 * 1024
            } else if action == "order" {
                256 * 1024
            } else {
                4096
            };
            body(request, limit).await?
        };
        if action == "tracks" && method == Method::POST {
            b["tracks"] = canonical_tracks(&state, &token, &user.access, &b["tracks"]).await?;
        }
        let access = user.access.clone();
        let mut result = state
            .store
            .call(move |c| {
                library::playlist_action(
                    c,
                    &id,
                    &p,
                    (&action, track.as_deref()),
                    &access,
                    method.as_str(),
                    b,
                )
            })
            .await
            .map_err(|mut err| {
                if let Some(details) = err.details.as_mut() {
                    user.access.filter_library(details);
                }
                err
            })?;
        user.access.filter_library(&mut result);
        return Ok(state.response(result));
    }
    if path == "/api/v1/following" {
        methods(&method, &["GET"])?;
        let mut result = state
            .store
            .call(move |c| Ok(json!({"rev":db::rev(c,&id)?,"items":library::following(c,&id)?})))
            .await?;
        user.access.filter_library(&mut result);
        return Ok(state.response(result));
    }
    if let Some(encoded) = path
        .strip_prefix("/api/v1/following/")
        .filter(|s| !s.is_empty() && !s.contains('/'))
    {
        methods(&method, &["PUT", "DELETE"])?;
        let target = decode(encoded)?;
        user.access.check(&target)?;
        let delete = method == Method::DELETE;
        let b = if delete {
            json!({})
        } else {
            body(request, 8192).await?;
            let mut artist = state
                .detail("artists", &target, &token, &user.access)
                .await?["artist"]
                .clone();
            artwork_urls(&mut artist, &state.public_url, true);
            artist
        };
        return Ok(state.response(
            state
                .store
                .call(move |c| library::follow(c, &id, &target, b, delete))
                .await?,
        ));
    }
    for (prefix, kind) in [
        ("/api/v1/library/saved-albums/", "albums"),
        ("/api/v1/library/saved-playlists/", "playlists"),
    ] {
        if let Some(encoded) = path
            .strip_prefix(prefix)
            .filter(|s| !s.is_empty() && !s.contains('/'))
        {
            methods(&method, &["PUT", "DELETE"])?;
            let target = decode(encoded)?;
            user.access.check(&target)?;
            library::reference(&target)?;
            if method == Method::DELETE {
                return Ok(state.response(
                    state
                        .store
                        .call(move |c| library::save(c, &id, &target, kind, None))
                        .await?,
                ));
            }
            if headers.contains_key("content-length") || headers.contains_key("transfer-encoding") {
                body(request, 1024).await?;
            }
            let already = state
                .store
                .call({
                    let id = id.clone();
                    let target = target.clone();
                    move |c| {
                        let sql = if kind == "albums" {
                            "SELECT 1 FROM saved_albums WHERE user_id=? AND album_id=?"
                        } else {
                            "SELECT 1 FROM saved_playlists WHERE user_id=? AND playlist_id=?"
                        };
                        Ok(one(c, sql, rusqlite::params![id, target])?.is_some())
                    }
                })
                .await?;
            if already {
                return Ok(state.response(
                    state
                        .store
                        .call(move |c| Ok(json!({"rev":db::rev(c,&id)?})))
                        .await?,
                ));
            }
            let data = state.detail(kind, &target, &token, &user.access).await?;
            if data["id"] != target || data["title"].as_str().is_none_or(|t| t.trim().is_empty()) {
                return Err(ApiError::new(502, "PROVIDER_INVALID_RESPONSE"));
            }
            let mut snapshot = json!({});
            let fields = if kind == "albums" {
                vec!["id", "title", "artist", "artistId", "year", "coverUrl"]
            } else {
                vec![
                    "id",
                    "title",
                    "coverUrl",
                    "sourceTrackCount",
                    "unavailableTrackCount",
                    "indexedAt",
                    "collection",
                ]
            };
            for field in fields {
                if let Some(value) = data.get(field) {
                    snapshot[field] = value.clone();
                }
            }
            snapshot["trackCount"] = json!(
                data["tracks"]
                    .as_array()
                    .map(|a| a.len())
                    .unwrap_or_else(|| data["trackCount"].as_u64().unwrap_or(0) as usize)
            );
            artwork_urls(&mut snapshot, &state.public_url, true);
            return Ok(state.response(
                state
                    .store
                    .call(move |c| library::save(c, &id, &target, kind, Some(snapshot)))
                    .await?,
            ));
        }
    }
    Err(ApiError::missing())
}
fn encode(id: &str) -> String {
    url::form_urlencoded::byte_serialize(id.as_bytes()).collect()
}
pub(crate) fn artwork_urls(value: &mut Value, public_url: &str, normalize: bool) {
    match value {
        Value::Array(items) => {
            for item in items {
                artwork_urls(item, public_url, normalize);
            }
        }
        Value::Object(items) => {
            for (key, item) in items {
                if ["coverUrl", "coverUrlHi", "imageUrl", "audioUrl"].contains(&key.as_str()) {
                    if let Some(s) = item.as_str() {
                        if normalize
                            && !public_url.is_empty()
                            && s.starts_with(&format!("{public_url}/api/v1/"))
                        {
                            *item = json!(&s[public_url.len()..]);
                        } else if !normalize && s.starts_with("/api/v1/") {
                            *item = json!(format!("{public_url}{s}"));
                        }
                    }
                } else {
                    artwork_urls(item, public_url, normalize);
                }
            }
        }
        _ => {}
    }
}
async fn canonical_track(state: &App, token: &str, access: &Access, raw: &Value) -> Result<Value> {
    let id = raw["id"]
        .as_str()
        .ok_or_else(|| ApiError::invalid("A track ID is required."))?;
    library::reference(id)?;
    let mut value = state.detail("tracks", id, token, access).await?;
    if value["id"] != id {
        return Err(ApiError::new(502, "PROVIDER_INVALID_RESPONSE"));
    }
    artwork_urls(&mut value, &state.public_url, true);
    Ok(value)
}
async fn canonical_tracks(state: &App, token: &str, access: &Access, raw: &Value) -> Result<Value> {
    let items = raw
        .as_array()
        .ok_or_else(|| ApiError::invalid("tracks/favorites must be an array."))?;
    if items.len() > 5000 {
        return Err(ApiError::limit());
    }
    let mut seen = std::collections::HashSet::new();
    let mut distinct = Vec::with_capacity(items.len());
    for item in items {
        let id = item["id"]
            .as_str()
            .ok_or_else(|| ApiError::invalid("A track ID is required."))?;
        access.check(id)?;
        if seen.insert(id) {
            distinct.push(item)
        }
    }
    let mut out = Vec::with_capacity(distinct.len());
    if let Backend::Native(catalog) = &state.backend {
        let ids = distinct
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        let mut resolved = catalog
            .live()
            .resolve("tracks", &ids, access, false)
            .await?;
        for id in ids {
            let mut item = resolved.remove(id).ok_or_else(ApiError::missing)?;
            artwork_urls(&mut item, &state.public_url, true);
            out.push(item);
        }
        return Ok(Value::Array(out));
    }
    // Bound catalog requests while preserving order and failing before any DB mutation.
    for batch in distinct.chunks(8) {
        out.extend(
            futures_util::future::try_join_all(
                batch
                    .iter()
                    .map(|v| canonical_track(state, token, access, v)),
            )
            .await?,
        );
    }
    Ok(Value::Array(out))
}
async fn canonical_playlist(
    state: &App,
    token: &str,
    access: &Access,
    body: &mut Value,
) -> Result<()> {
    library::name(body)?;
    let tracks = body
        .as_object_mut()
        .and_then(|v| v.remove("tracks"))
        .unwrap_or(json!([]));
    body["tracks"] = canonical_tracks(state, token, access, &tracks).await?;
    Ok(())
}
async fn canonical_import(
    state: &App,
    token: &str,
    access: &Access,
    body: &mut Value,
) -> Result<()> {
    if body["playlists"].as_array().is_some_and(|a| a.len() > 200) {
        return Err(ApiError::limit());
    }
    let favorites = body
        .as_object_mut()
        .and_then(|v| v.remove("favorites"))
        .unwrap_or(json!([]));
    body["favorites"] = canonical_tracks(state, token, access, &favorites).await?;
    if let Some(playlists) = body.get_mut("playlists") {
        for p in playlists
            .as_array_mut()
            .ok_or_else(|| ApiError::invalid("playlists must be an array."))?
        {
            if !p.is_object() {
                return Err(ApiError::invalid("Expected a JSON object."));
            }
            canonical_playlist(state, token, access, p).await?;
        }
    }
    Ok(())
}
async fn admin(state: Arc<App>, user: User, request: Request) -> Result<Response> {
    if user.role != "admin" {
        return Err(ApiError::new(403, "ADMIN_REQUIRED"));
    }
    let path = request.uri().path().to_string();
    let method = request.method().clone();
    if path == "/api/v1/admin/users" {
        if method == Method::GET {
            return Ok(state.response(state.store.call(|c|Ok(json!({"items":rows(c,"SELECT u.id,u.username,u.role,EXISTS(SELECT 1 FROM external_identities e WHERE e.user_id=u.id AND managed=1) AS managed,(SELECT count(*) FROM sessions s WHERE s.user_id=u.id AND s.expires_at>?) AS sessions,(SELECT count(*) FROM favorites f WHERE f.user_id=u.id) AS favorites,(SELECT count(*) FROM playlists p WHERE p.user_id=u.id) AS playlists FROM users u ORDER BY u.username COLLATE NOCASE",[db::now()])?}))).await?));
        }
        methods(&method, &["POST"])?;
        let b = body(request, 4096).await?;
        let username = b["username"].as_str().unwrap_or("").to_string();
        let role = match b.get("role") {
            None | Some(Value::Null) => "user",
            Some(Value::String(role)) => role.as_str(),
            _ => return Err(ApiError::invalid("Invalid username or role.")),
        }
        .to_string();
        if !auth::valid_username(&username, 4) || !["admin", "user"].contains(&role.as_str()) {
            return Err(ApiError::invalid("Invalid username or role."));
        }
        let hash = state
            .auth
            .make_hash(
                b["password"]
                    .as_str()
                    .ok_or_else(|| ApiError::invalid("Invalid password."))?
                    .into(),
            )
            .await?;
        let result = state
            .store
            .call(move |c| {
                transaction(c, |c| {
                    if one(c, "SELECT 1 FROM users WHERE username=?", [&username])?.is_some() {
                        return Err(ApiError::new(409, "USERNAME_TAKEN"));
                    }
                    let id = uuid::Uuid::new_v4().to_string();
                    c.execute(
                        "INSERT INTO users (id,username,hash,role) VALUES (?,?,?,?)",
                        rusqlite::params![id, username, hash, role],
                    )?;
                    c.execute(
                        "INSERT INTO admin_events(at,actor,action,target) VALUES(?,?,'user_add',?)",
                        rusqlite::params![db::now(), user.username, username],
                    )?;
                    Ok(json!({"user":{"id":id,"username":username,"role":role}}))
                })
            })
            .await?;
        let mut res = state.response(result);
        *res.status_mut() = StatusCode::CREATED;
        return Ok(res);
    }
    let parts: Vec<_> = path
        .strip_prefix("/api/v1/admin/users/")
        .unwrap()
        .split('/')
        .collect();
    if parts.len() > 2 || parts[0].is_empty() {
        return Err(ApiError::missing());
    }
    let username = decode(parts[0])?;
    let action = parts.get(1).copied().unwrap_or("");
    let target = state
        .store
        .call({
            let username = username.clone();
            move |c| {
                one(
                    c,
                    "SELECT id,username,role FROM users WHERE username=?",
                    [username],
                )?
                .ok_or_else(ApiError::missing)
            }
        })
        .await?["id"]
        .as_str()
        .unwrap()
        .to_string();
    match action {
        "password" => {
            methods(&method, &["POST"])?;
            let b = body(request, 4096).await?;
            let hash = state
                .auth
                .make_hash(
                    b["password"]
                        .as_str()
                        .ok_or_else(|| ApiError::invalid("Invalid password."))?
                        .into(),
                )
                .await?;
            Ok(state.response(
                state
                    .store
                    .call(move |c| {
                        transaction(c, |c| {
                            if one(
                                c,
                                "SELECT 1 FROM external_identities WHERE user_id=? AND managed=1",
                                [&target],
                            )?
                            .is_some()
                            {
                                return Err(ApiError::new(409, "MANAGED_ACCOUNT"));
                            }
                            let n = c.execute("DELETE FROM sessions WHERE user_id=?", [&target])?;
                            c.execute(
                                "UPDATE users SET hash=? WHERE id=?",
                                rusqlite::params![hash, target],
                            )?;
                            c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES(?,?,'user_passwd',?)",
                                rusqlite::params![db::now(),user.username,username])?;
                            Ok(json!({"ok":true,"sessionsRevoked":n}))
                        })
                    })
                    .await?,
            ))
        }
        "revoke" => {
            methods(&method, &["POST"])?;
            Ok(state.response(
                state
                    .store
                    .call(move |c| transaction(c,|c| {
                        let n = c.execute("DELETE FROM sessions WHERE user_id=?", [target])?;
                        c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES(?,?,'user_revoke',?)",
                            rusqlite::params![db::now(),user.username,username])?;
                        Ok(json!({"ok":true,"sessionsRevoked":n}))
                    }))
                    .await?,
            ))
        }
        "" => {
            methods(&method, &["DELETE"])?;
            let b = body(request, 1024).await?;
            if b["confirm"] != username {
                return Err(ApiError::new(400, "CONFIRM_REQUIRED"));
            }
            if target == user.id {
                return Err(ApiError::invalid(
                    "Administrators cannot delete their own accounts through the API.",
                ));
            }
            Ok(state.response(
                state
                    .store
                    .call(move |c| transaction(c,|c| {
                        if one(
                            c,
                            "SELECT 1 FROM external_identities WHERE user_id=? AND managed=1",
                            [&target],
                        )?
                        .is_some()
                        {
                            return Err(ApiError::new(409, "MANAGED_ACCOUNT"));
                        }
                        if one(c, "SELECT 1 FROM instance_link WHERE owner=?", [&target])?.is_some()
                        {
                            return Err(ApiError::new(409, "LINK_OWNER"));
                        }
                        if c.execute("DELETE FROM users WHERE id=?", [target])? == 0 {
                            return Err(ApiError::missing());
                        }
                        c.execute("INSERT INTO admin_events(at,actor,action,target) VALUES(?,?,'user_del',?)",
                            rusqlite::params![db::now(),user.username,username])?;
                        Ok(json!({"ok":true,"deleted":username}))
                    }))
                    .await?,
            ))
        }
        _ => Err(ApiError::missing()),
    }
}
