//! Optional local reverse-proxy entry for an owner's directly reachable node.
//! The operator agent publishes the origin only after the DNS and TLS checks.
//! This socket shares the music library, never the administration surface.
use super::{App, entry};
use crate::{error::ApiError, relay};
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;

pub(super) fn configured() -> bool {
    std::env::var("DUOMUSIC_DIRECT_LISTEN").is_ok_and(|v| !v.is_empty())
}
fn accepted(origin: &str, zone: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    if url.scheme() != "https"
        || url.origin().ascii_serialization() != origin
        || url.port().is_some_and(|p| p < 1024)
    {
        return false;
    }
    let Some((head, suffix)) = url.host_str().and_then(|v| v.split_once('.')) else {
        return false;
    };
    if zone != suffix {
        return false;
    }
    head.replace('-', ".")
        .parse::<std::net::Ipv4Addr>()
        .is_ok_and(|ip| {
            duomusic_protocol::direct::public(ip) && head == ip.to_string().replace('.', "-")
        })
}
async fn load(origin_file: &Path, app: &App) -> Option<String> {
    let zone = app.remote.direct_zone(&app.store.server_id)?;
    let meta = tokio::fs::symlink_metadata(origin_file).await.ok()?;
    if !meta.is_file() || meta.len() > 512 || meta.modified().ok()?.elapsed().ok()?.as_secs() >= 180
    {
        return None;
    }
    let text = tokio::fs::read_to_string(origin_file).await.ok()?;
    let origin = text.trim();
    accepted(origin, &zone).then(|| origin.to_owned())
}
fn local_origin(value: &str, primary: &str) -> bool {
    let (Ok(lan), Ok(wan)) = (url::Url::parse(value), url::Url::parse(primary)) else {
        return false;
    };
    if lan.origin().ascii_serialization() != value
        || lan.scheme() != "https"
        || lan.port() != wan.port()
    {
        return false;
    }
    let Some((head, suffix)) = lan.host_str().and_then(|h| h.split_once('.')) else {
        return false;
    };
    duomusic_protocol::direct::lan_head(head)
        && wan
            .host_str()
            .and_then(|h| h.split_once('.'))
            .is_some_and(|(_, zone)| zone == suffix)
}
async fn load_all(path: &Path, app: &App) -> Vec<String> {
    let Some(primary) = load(path, app).await else {
        return Vec::new();
    };
    let mut list = vec![primary];
    let path = path.with_extension("lan");
    if let Ok(meta) = tokio::fs::symlink_metadata(&path).await
        && meta.is_file()
        && meta.len() <= 512
        && meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() < 180)
        && let Ok(text) = tokio::fs::read_to_string(path).await
        && local_origin(text.trim(), &list[0])
    {
        list.push(text.trim().to_owned())
    }
    list
}
type Live = watch::Receiver<Vec<Arc<App>>>;
fn preflight(headers: &HeaderMap, path: &str) -> Option<Method> {
    let method = Method::from_bytes(
        headers
            .get(header::ACCESS_CONTROL_REQUEST_METHOD)?
            .as_bytes(),
    )
    .ok()?;
    if !path.starts_with("/api/v1") || method == Method::CONNECT || !relay::permits(&method, path) {
        return None;
    }
    for names in headers.get_all(header::ACCESS_CONTROL_REQUEST_HEADERS) {
        for name in names.to_str().ok()?.split(',') {
            if !matches!(
                name.trim().to_ascii_lowercase().as_str(),
                "accept"
                    | "content-type"
                    | "range"
                    | "if-range"
                    | "if-none-match"
                    | "if-modified-since"
            ) {
                return None;
            }
        }
    }
    Some(method)
}

fn allow_player(mut response: Response, origin: HeaderValue) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static(
        "Accept-Ranges, Content-Range, ETag, Last-Modified, X-Audio-Codec, X-Audio-Bitrate, X-Audio-Sample-Rate, X-Audio-Duration",
    ));
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
    response
}
async fn incoming(State(live): State<Live>, request: Request) -> Response {
    let host = request.headers().get("host").and_then(|v| v.to_str().ok());
    let Some(app) = live
        .borrow()
        .iter()
        .find(|app| app.public_url.strip_prefix("https://") == host)
        .cloned()
    else {
        return if live.borrow().is_empty() {
            ApiError::new(503, "DIRECT_DISABLED").into_response()
        } else {
            ApiError::missing().into_response()
        };
    };
    if !app.remote.prefer_direct() {
        return ApiError::missing().into_response();
    }
    let path = request.uri().path();
    let headers = request.headers();
    let origin = headers.get(header::ORIGIN);
    if origin.is_some()
        && (headers.get_all(header::ORIGIN).iter().count() != 1
            || !app.connect.browser_origin(headers))
    {
        return ApiError::new(403, "ORIGIN_FORBIDDEN").into_response();
    }
    let player = origin
        .filter(|o| app.link.as_ref().is_some_and(|l| *o == l.web.as_str()))
        .cloned();
    if request.method() == Method::OPTIONS {
        let (Some(origin), Some(method)) = (player, preflight(headers, path)) else {
            return ApiError::missing().into_response();
        };
        let mut reply = StatusCode::NO_CONTENT.into_response();
        let h = reply.headers_mut();
        if app.public_url.starts_with("https://lan-")
            && headers
                .get("access-control-request-private-network")
                .is_some_and(|v| v == "true")
        {
            h.insert(
                "access-control-allow-private-network",
                HeaderValue::from_static("true"),
            );
        }
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_str(method.as_str()).unwrap(),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "Accept, Content-Type, Range, If-Range, If-None-Match, If-Modified-Since",
            ),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        h.insert(
            header::VARY,
            HeaderValue::from_static(
                "Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network",
            ),
        );
        return allow_player(reply, origin);
    }
    if !relay::permits(request.method(), path) {
        return ApiError::missing().into_response();
    }
    let Some(origin) = player else {
        return entry(State(app), request).await;
    };
    if !path.starts_with("/api/v1")
        || headers.contains_key(header::AUTHORIZATION)
        || (path.starts_with("/api/v1/audio/")
            && !matches!(
                crate::catalog::downloads::requested(request.uri().query()),
                Ok(false)
            ))
    {
        return allow_player(
            ApiError::new(403, "PLAYER_FORBIDDEN").into_response(),
            origin,
        );
    }
    allow_player(entry(State(app), request).await, origin)
}
pub(super) async fn serve(app: &Arc<App>) -> std::result::Result<(), Box<dyn std::error::Error>> {
    if !configured() {
        return Ok(());
    }
    let addr: SocketAddr = std::env::var("DUOMUSIC_DIRECT_LISTEN")?.parse()?;
    let path = PathBuf::from(std::env::var("DUOMUSIC_DIRECT_FILE")?);
    if !addr.ip().is_loopback() || !path.is_absolute() || app.link.is_none() {
        return Err("Direct HTTPS needs a loopback listener, an absolute state file and an account directory".into());
    }
    let socket = tokio::net::TcpListener::bind(addr).await?;
    let (writer, live) = watch::channel::<Vec<Arc<App>>>(Vec::new());
    let weak = Arc::downgrade(app);
    tokio::spawn(async move {
        loop {
            let Some(app) = weak.upgrade() else { break };
            let urls = load_all(&path, &app).await;
            if !writer
                .borrow()
                .iter()
                .map(|v| v.public_url.as_str())
                .eq(urls.iter().map(String::as_str))
            {
                writer.send_replace(
                    urls.into_iter()
                        .map(|url| {
                            let mut site = (*app).clone();
                            site.auth = app.auth.for_direct(&url);
                            site.connect = app
                                .connect
                                .for_direct(&url, &app.link.as_ref().unwrap().web);
                            site.public_url = url;
                            site.private_art = true;
                            Arc::new(site)
                        })
                        .collect(),
                );
            }
            drop(app);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let router = Router::new().fallback(incoming).with_state(live);
    tokio::spawn(async move {
        if axum::serve(socket, router).await.is_err() {
            eprintln!("Direct node HTTPS listener stopped.");
        }
    });
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lan_requires_its_verified_primary_label_and_port() {
        let base = "https://88-2-3-4.node.example:32443";
        assert!(super::local_origin(
            "https://lan-0011aabbccddeeff.node.example:32443",
            base
        ));
        for other in [
            "https://lan-0011aabbccddeeff.next.example:32443",
            "http://lan-0011aabbccddeeff.node.example:32443",
            "https://lan-0011aabbccddeeff.node.example:32444",
            "https://127.0.0.1:32443",
            "https://lan-short.node.example:32443",
        ] {
            assert!(!super::local_origin(other, base));
        }
    }
    #[test]
    fn browser_preflight_allows_only_the_music_api_and_known_headers() {
        let mut h = HeaderMap::new();
        h.insert(
            header::ACCESS_CONTROL_REQUEST_METHOD,
            HeaderValue::from_static("POST"),
        );
        h.insert(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            HeaderValue::from_static("Content-Type, Range"),
        );
        assert_eq!(preflight(&h, "/api/v1/auth/exchange"), Some(Method::POST));
        assert!(preflight(&h, "/api/v1/admin/sources").is_none());
        assert!(preflight(&h, "/api/v1/auth/login").is_none());
        h.insert(
            header::ACCESS_CONTROL_REQUEST_METHOD,
            HeaderValue::from_static("GET"),
        );
        assert!(preflight(&h, "/manage").is_none());
        assert_eq!(
            preflight(&h, "/api/v1/audio/local%3At_1"),
            Some(Method::GET)
        );
        h.append(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            HeaderValue::from_static("authorization"),
        );
        assert!(preflight(&h, "/api/v1/audio/local%3At_1").is_none());
    }
    #[test]
    fn private_proxy_requires_the_exact_bound_public_hostname() {
        let zone = "abcdef.play.example.test";
        assert!(accepted(
            "https://88-15-5-51.abcdef.play.example.test:32443",
            zone
        ));
        for value in [
            "https://127-0-0-1.abcdef.play.example.test",
            "https://88-15-5-51.wrong.play.example.test",
            "http://88-15-5-51.abcdef.play.example.test",
            "https://user@88-15-5-51.abcdef.play.example.test",
            "https://88-15-5-51.abcdef.play.example.test/path",
            "https://88-15-5-51.abcdef.play.example.test:25",
        ] {
            assert!(!accepted(value, zone))
        }
    }
}
