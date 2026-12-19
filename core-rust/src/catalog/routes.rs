use super::{
    Access, Catalog, Driver, Page, Query,
    media::{self, AudioOptions},
};
use crate::{
    auth::User,
    db::{self, Store},
    error::{ApiError, Result},
    library,
    server::{artwork_urls, body, decode, methods},
};
use axum::{
    Json,
    body::Body,
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::future::join_all;
use serde_json::{Value, json};

fn combine(results: &[Value], kind: &str) -> Vec<Value> {
    // Each responding source gets a turn before the first can fill the page.
    let mut groups = results
        .iter()
        .filter_map(|r| r[kind].as_array().map(|a| a.iter()))
        .collect::<Vec<_>>();
    let mut merged = Vec::new();
    while merged.len() < 200 {
        let n = merged.len();
        for group in &mut groups {
            if let Some(item) = group.next() {
                merged.push(item.clone());
                if merged.len() == 200 {
                    break;
                }
            }
        }
        if n == merged.len() {
            break;
        }
    }
    merged
}

impl Catalog {
    fn inventory_revision(&self, access: &Access) -> String {
        let availability = self
            .sources
            .iter()
            .filter(|s| access.allows(&s.id))
            .map(|s| match &s.driver {
                Driver::Http(r) => r.version(),
                Driver::Local(l) => l.version(),
            })
            .collect::<Vec<_>>();
        crate::auth::digest(&json!([self.revision, access.sources, availability]).to_string())
    }
    async fn discover(
        &self,
        selection: Option<&str>,
        q: Option<&str>,
        following: &[String],
        access: &Access,
    ) -> Result<Value> {
        let selected = match selection.or_else(|| self.default_for(access)) {
            Some("all") => self
                .sources
                .iter()
                .filter(|s| access.allows(&s.id))
                .collect(),
            Some(id) => vec![self.source(id, access)?],
            None => vec![],
        };
        let mut sources = vec![];
        let mut data = vec![];
        let calls = selected.iter().map(|s| s.discover(q, following));
        for (src, res) in selected.iter().zip(join_all(calls).await) {
            match res {
                Ok(mut r) => {
                    sources.push(json!({"id":src.id,"available":true}));
                    if !following.is_empty() && !r["followed"].is_array() {
                        let items = r["albums"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|a| {
                                a["artistId"]
                                    .as_str()
                                    .is_some_and(|s| following.iter().any(|id| id == s))
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        r["followed"] = json!(items);
                    }
                    data.push(r)
                }
                Err(e) => sources.push(json!({"id":src.id,"available":false,"error":e.code})),
            }
        }
        let mut out = json!({"sources":sources});
        if q.is_some() {
            for kind in ["tracks", "albums", "artists", "playlists"] {
                out[kind] = json!(combine(&data, kind));
            }
        } else {
            for (kind, title) in [
                ("albums", "Tu música"),
                ("artists", "Artistas"),
                ("playlists", "Playlists"),
                ("followed", "Artistas que sigues"),
            ] {
                out[kind] = json!({"title":title,"items":combine(&data,kind)});
            }
            out["pools"] = out["playlists"].clone();
        }
        Ok(out)
    }
    async fn playback(&self, b: Value, access: &Access) -> Result<Value> {
        let id = b["trackId"]
            .as_str()
            .ok_or_else(|| ApiError::invalid("A track ID is required."))?;
        let source = self.resource(id, access)?;
        let mut params = Query::new();
        for key in ["quality", "format", "layout", "spatial"] {
            if let Some(v) = b.get(key) {
                let value = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(v) if key == "spatial" => u8::from(*v).to_string(),
                    _ => return Err(ApiError::invalid("Invalid audio option.")),
                };
                params.insert(key.into(), value);
            }
        }
        let options = AudioOptions::from_query(&params)?;
        let track = self.detail("tracks", id, access).await?;
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(options.params())
            .finish();
        let audio = format!("/api/v1/audio/{}?{query}", id.replace(':', "%3A"));
        // A module may prepare the track as protected audio: the descriptor then
        // carries the ClearKey keys and the DASH manifest of that rendition, and
        // the same audio route serves its CENC bytes without any transcoding.
        if let Driver::Http(remote) = &source.driver
            && let Some(drm) = remote.playback(id, &options).await?
        {
            let mut info = json!({"sourceCodec":track["codec"],"duration":track["duration"],"provider":source.id,"seekable":true,
            "replayGainDb":track["replayGainDb"],"replayPeak":track["replayPeak"]});
            for field in ["codec", "bitrate", "sampleRate"] {
                if drm["info"][field].as_i64().map(|n| n != 0).unwrap_or(true)
                    && drm["info"][field] != ""
                {
                    info[field] = drm["info"][field].clone();
                }
            }
            return Ok(
                json!({"trackId":id,"kind":"dash","audioUrl":audio,"delivery":"module","format":"cenc",
                "drm":drm["drm"],"keys":drm["keys"],"manifest":drm["manifest"],"info":info}),
            );
        }
        let (codec, mut delivery) = options.codec(track["codec"].as_str().unwrap_or_default());
        if !access.transcode
            && (delivery == "transcode"
                || options.quality != "original"
                || matches!(source.driver, Driver::Http(_)) && options.format != "original")
        {
            return Err(ApiError::new(403, "TRANSCODE_FORBIDDEN"));
        }
        if matches!(source.driver, Driver::Http(_)) {
            delivery = "module";
        }
        Ok(
            json!({"trackId":id,"kind":"progressive","audioUrl":audio,"delivery":delivery,"format":options.format,
            "info":{"codec":codec,"sourceCodec":track["codec"],"duration":track["duration"],"provider":source.id,"seekable":true,"replayGainDb":track["replayGainDb"],"replayPeak":track["replayPeak"]}}),
        )
    }
    pub async fn handle(
        &self,
        request: Request,
        user: Option<&User>,
        store: &Store,
        public_url: &str,
    ) -> Result<Response> {
        let path = request
            .uri()
            .path()
            .strip_prefix("/api/v1/")
            .ok_or_else(ApiError::missing)?
            .to_owned();
        let method = request.method().clone();
        let headers = request.headers();
        let q: Query = url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
        let source_id = q
            .get("source")
            .or_else(|| q.get("provider"))
            .filter(|v| !v.is_empty())
            .map(String::as_str);
        let full = Access::default();
        let access = user.map(|u| &u.access).unwrap_or(&full);
        let reply = |mut v: Value| {
            if !public_url.is_empty() {
                artwork_urls(&mut v, public_url, false);
            }
            Json(v).into_response()
        };
        let parts: Vec<&str> = path.split('/').collect();
        if let ["catalog", "artwork", encoded] = parts.as_slice() {
            methods(&method, &["GET", "HEAD"])?;
            let id = decode(encoded)?;
            let source = self.resource(&id, access)?;
            if access.clean_only && matches!(source.driver, Driver::Local(_)) {
                self.detail("tracks", &id, access).await?;
            }
            return match &source.driver {
                Driver::Local(local) => {
                    if let Some((kind, bytes)) = local.image_override(&id).await? {
                        return Response::builder()
                            .header("content-type", kind)
                            .header("content-length", bytes.len())
                            .header("cache-control", "private, no-store")
                            .body(if method == Method::HEAD {
                                Body::empty()
                            } else {
                                Body::from(bytes)
                            })
                            .map_err(|_| ApiError::missing());
                    }
                    self.media
                        .artwork(
                            local.file(&id).await?,
                            method == Method::HEAD,
                            headers,
                            user.is_none(),
                        )
                        .await
                }
                Driver::Http(r) => r.stream(&id, method, headers, None, &[]).await,
            };
        }
        let user = user.ok_or_else(ApiError::unauthenticated)?;
        if path == "playback" {
            methods(&method, &["POST"])?;
            return Ok(reply(
                self.playback(body(request, 8192).await?, access).await?,
            ));
        }
        if path == "admin/scan" {
            if user.role != "admin" {
                return Err(ApiError::new(403, "ADMIN_REQUIRED"));
            }
            methods(&method, &["GET", "POST"])?;
            let post = method == Method::POST;
            if post
                && q.get("allowEmpty").is_some_and(|s| s == "true")
                && source_id.is_none()
                && self
                    .sources
                    .iter()
                    .filter(|s| matches!(s.driver, Driver::Local(_)))
                    .count()
                    > 1
            {
                return Err(ApiError::invalid(
                    "Select a single library to confirm an empty scan.",
                ));
            }
            let confirmation = q.get("confirmChanges").map(String::as_str);
            if post
                && user.access.online
                && (confirmation.is_some() || q.get("allowEmpty").is_some_and(|s| s == "true"))
            {
                return Err(ApiError::new(403, "LOCAL_ADMIN_REQUIRED"));
            }
            if let Some(value) = confirmation {
                if !post
                    || source_id.is_none()
                    || q.contains_key("allowEmpty")
                    || value.len() != 64
                    || !value.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(ApiError::invalid(
                        "Choose a single library and its current review.",
                    ));
                }
                let review = self.scan_status(false, false, source_id, None);
                if review["review"]["confirmation"] != value || review["scanning"] == true {
                    return Err(ApiError::new(409, "STALE_SCAN_REVIEW"));
                }
            }
            let info = self.scan_status(
                post,
                q.get("allowEmpty").is_some_and(|s| s == "true"),
                source_id,
                confirmation,
            );
            if info["libraries"].as_object().is_none_or(|m| m.is_empty()) {
                return Err(ApiError::new(404, "LOCAL_SOURCE_DISABLED"));
            }
            return Ok((
                if post {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::OK
                },
                Json(info),
            )
                .into_response());
        }
        if let [kind @ ("audio" | "lyrics"), encoded] = parts.as_slice() {
            methods(&method, &["GET", "HEAD"])?;
            let id = decode(encoded)?;
            let source = self.resource(&id, access)?;
            if access.clean_only {
                self.detail("tracks", &id, access).await?;
            }
            if *kind == "audio" {
                let options = AudioOptions::from_query(&q)?;
                if options.hls {
                    // URI de los segmentos: la misma petición con layout=2 (la
                    // ruta completa que recibe el servidor; válida directa y
                    // por la pasarela).
                    let parts =
                        url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                            .filter(|(k, _)| k != "layout")
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect::<Vec<_>>();
                    let mut pairs = parts.clone();
                    pairs.push(("layout".into(), "2".into()));
                    let segment_query = url::form_urlencoded::Serializer::new(String::new())
                        .extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                        .finish();
                    let segment_uri = format!("{}?{segment_query}", request.uri().path());
                    let stream_options = AudioOptions {
                        hls: false,
                        ..options.clone()
                    };
                    let prefix = match &source.driver {
                        Driver::Http(r) => r.prefix(&id, &stream_options).await?,
                        Driver::Local(s) => {
                            let file = s.file(&id).await?;
                            let (mut f, ..) = self
                                .media
                                .audio_file(file, stream_options, access.transcode, false)
                                .await?;
                            use tokio::io::AsyncReadExt;
                            let mut buf = vec![0u8; 65536];
                            let mut len = 0usize;
                            loop {
                                let read = f
                                    .read(&mut buf[len..])
                                    .await
                                    .map_err(|_| ApiError::new(502, "SOURCE_UNAVAILABLE"))?;
                                if read == 0 {
                                    break;
                                }
                                len += read;
                                if len == buf.len() {
                                    break;
                                }
                            }
                            buf.truncate(len);
                            Some(buf)
                        }
                    };
                    let prefix = prefix.unwrap_or_default();
                    let index = match super::sidx::parse(&prefix) {
                        Some(index) => index,
                        None => {
                            let mut e = ApiError::new(422, "AUDIO_NOT_SUPPORTED");
                            e.message = format!("prefijo {} bytes", prefix.len());
                            return Err(e);
                        }
                    };
                    return hls_playlist(
                        &index,
                        &segment_uri,
                        &method,
                        source.stream_access.clone(),
                    );
                }
                let download = super::downloads::requested(request.uri().query())?;
                let background = q.get("prepare").is_some_and(|s| s == "1");
                if background
                    && (download
                        || method != Method::HEAD
                        || options.quality == "original"
                        || !matches!(source.driver, Driver::Local(_)))
                {
                    return Err(ApiError::invalid(
                        "Preparation requires a local converted HEAD request.",
                    ));
                }
                if download && !access.download {
                    return Err(ApiError::new(403, "DOWNLOAD_FORBIDDEN"));
                }
                if !access.transcode
                    && (options.quality != "original"
                        || matches!(source.driver, Driver::Http(_)) && options.format != "original")
                {
                    return Err(ApiError::new(403, "TRANSCODE_FORBIDDEN"));
                }
                // Modules own the parameter language of the audio they serve,
                // and a protected MPD addresses its init and media segments on
                // this same route, so the rest of the query follows the
                // canonical options verbatim.
                let extra: Vec<(String, String)> = q
                    .iter()
                    .filter(|(key, _)| {
                        !matches!(
                            key.as_str(),
                            "quality"
                                | "format"
                                | "layout"
                                | "spatial"
                                | "source"
                                | "provider"
                                | "download"
                                | "prepare"
                        )
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                let mut metadata = Value::Null;
                let mut reply = match &source.driver {
                    Driver::Local(s) => {
                        let file = s.file(&id).await?;
                        if download {
                            metadata = file.track.clone();
                        }
                        self.media
                            .audio(
                                file,
                                &method,
                                headers,
                                options,
                                access.transcode,
                                background,
                            )
                            .await
                    }
                    Driver::Http(r) => {
                        if download {
                            if r.capabilities(false).await?["download"] != true {
                                return Err(ApiError::new(403, "SOURCE_DOWNLOAD_FORBIDDEN"));
                            }
                            metadata = r.detail("tracks", &id).await?;
                        }
                        r.stream(&id, method, headers, Some(options), &extra).await
                    }
                }?;
                if download {
                    super::downloads::attachment(&mut reply, &id, &metadata)?;
                }
                if !source.stream_access.active() {
                    return Err(ApiError::new(404, "SOURCE_NOT_FOUND"));
                }
                reply.extensions_mut().insert(source.stream_access.clone());
                return Ok(reply);
            }
            let lyrics = match &source.driver {
                Driver::Local(s) => media::lyrics(s.file(&id).await?).await?,
                Driver::Http(r) => r.lyrics(&id).await?.map(|s| {
                    media::module_lyrics(
                        s,
                        q.get("duration")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or_default(),
                    )
                }),
            };
            let Some(text) = lyrics else {
                return Ok(StatusCode::NO_CONTENT.into_response());
            };
            return Ok(Response::builder()
                .header("content-type", "application/ttml+xml; charset=utf-8")
                .header("content-length", text.len())
                .header("x-lyrics-source", &source.id)
                .body(if method == Method::HEAD {
                    Body::empty()
                } else {
                    Body::from(text)
                })
                .unwrap());
        }
        if !matches!(parts.first(), Some(&"sources" | &"providers" | &"catalog")) {
            return Err(ApiError::missing());
        }
        methods(&method, &["GET"])?;
        let mut result = match parts.as_slice() {
            ["sources" | "providers"] => {
                if q.get("revision")
                    .is_some_and(|v| *v == self.inventory_revision(access))
                {
                    return Ok(StatusCode::NOT_MODIFIED.into_response());
                }
                let mut items = json!({});
                let calls = self
                    .sources
                    .iter()
                    .filter(|s| access.allows(&s.id))
                    .map(|source| async { (&source.id, source.health().await) });
                for (id, s) in join_all(calls).await {
                    items[id] = s;
                }
                json!({"defaultSource":self.default_for(access),"configuration":self.configuration(access),"items":items,"revision":self.inventory_revision(access)})
            }
            ["catalog", "search"] => {
                let query = q.get("q").map_or("", String::as_str);
                if query.encode_utf16().count() > 300 || query.contains('\0') {
                    return Err(ApiError::invalid("Invalid search text."));
                }
                self.discover(source_id, Some(query), &[], access).await?
            }
            ["catalog", "featured"] => {
                let id = user.id.clone();
                let following = store
                    .call(move |c| library::following(c, &id))
                    .await?
                    .into_iter()
                    .filter_map(|r| r["id"].as_str().map(String::from))
                    .collect::<Vec<_>>();
                self.discover(source_id, None, &following, access).await?
            }
            ["catalog", "daily" | "discovery"] => {
                let r = self.discover(source_id, None, &[], access).await?;
                let shelves = if r["playlists"]["items"]
                    .as_array()
                    .is_none_or(|v| v.is_empty())
                {
                    json!([])
                } else {
                    json!([r["playlists"]])
                };
                json!({"generatedAt":db::now(),"sources":r["sources"],"shelves":shelves})
            }
            [
                "catalog",
                kind @ ("albums" | "artists" | "tracks" | "playlists"),
            ] => {
                if source_id == Some("all") {
                    return Err(ApiError::invalid("Paginated lists require one source."));
                }
                let page = Page::parse(&q)?;
                let mut value = if let Some(source) = source_id.or_else(|| self.default_for(access))
                {
                    match &self.source(source, access)?.driver {
                        Driver::Local(s) => s.list(kind, page).await?,
                        Driver::Http(r) => r.list(kind, None, page).await?,
                    }
                } else {
                    page.json(vec![], 0)
                };
                value[*kind] = value["items"].clone();
                value
            }
            [
                "catalog",
                kind @ ("albums" | "artists" | "tracks" | "playlists"),
                encoded,
            ] => self.detail(kind, &decode(encoded)?, access).await?,
            ["catalog", "artists", encoded, "tracks"] => {
                let id = decode(encoded)?;
                let page = Page::parse(&q)?;
                let mut value = match &self.resource(&id, access)?.driver {
                    Driver::Local(s) => s.artist_tracks(&id, page).await?,
                    Driver::Http(r) => r.list("tracks", Some(&id), page).await?,
                };
                value["tracks"] = value["items"].clone();
                value
            }
            ["catalog", "artists", encoded, "playlists"] => {
                let id = decode(encoded)?;
                self.detail("artists", &id, access).await?;
                json!({"artistId":id,"status":"empty","playlists":[]})
            }
            ["catalog", "tracks", encoded, "motion"] => {
                let id = decode(encoded)?;
                let track = self.detail("tracks", &id, access).await?;
                let mut value = json!({"id":id});
                for field in [
                    "coverMotionUrl",
                    "coverMotionTallUrl",
                    "coverMotionPoster",
                    "coverMotionTallPoster",
                ] {
                    if let Some(url) = track[field].as_str() {
                        value[field] = json!(url);
                    }
                }
                value
            }
            _ => return Err(ApiError::missing()),
        };
        access.clean_results(&mut result);
        Ok(reply(result))
    }
}

/// Lista HLS VOD de rangos de bytes sobre el fMP4 indexado: la consume el
/// reproductor nativo (AVPlayer en iOS) sin loader en el dispositivo.
fn hls_playlist(
    index: &super::sidx::Index,
    segment_uri: &str,
    method: &Method,
    access: super::StreamAccess,
) -> Result<Response> {
    let target = index
        .segments
        .iter()
        .map(|s| s.duration)
        .fold(0f64, f64::max)
        .ceil()
        .max(1.0) as u64;
    let mut body = String::with_capacity(64 + index.segments.len() * 96);
    body.push_str(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n",
    );
    body.push_str(&format!("#EXT-X-TARGETDURATION:{target}\n"));
    body.push_str(&format!(
        "#EXT-X-MAP:URI=\"{segment_uri}\",BYTERANGE=\"{}@0\"\n",
        index.init_length
    ));
    for s in &index.segments {
        body.push_str(&format!("#EXTINF:{:.6},\n", s.duration));
        body.push_str(&format!("#EXT-X-BYTERANGE:{}@{}\n", s.size, s.offset));
        body.push_str(&format!("{segment_uri}\n"));
    }
    body.push_str("#EXT-X-ENDLIST\n");

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(
            axum::http::header::CONTENT_TYPE,
            "application/vnd.apple.mpegurl",
        )
        .header(axum::http::header::CACHE_CONTROL, "private, no-store");
    if *method == Method::HEAD {
        response = response.header(axum::http::header::CONTENT_LENGTH, body.len());
        let mut response = response
            .body(Body::empty())
            .map_err(|_| ApiError::missing())?;
        response.extensions_mut().insert(access);
        return Ok(response);
    }
    let mut response = response
        .body(Body::from(body))
        .map_err(|_| ApiError::missing())?;
    response.extensions_mut().insert(access);
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_source_starvation() {
        let a = json!({"tracks":vec![1;200]});
        let b = json!({"tracks":vec![2;7]});
        let v = combine(&[a, b], "tracks");
        assert_eq!(v.len(), 200);
        assert_eq!(v.iter().filter(|n| **n == 2).count(), 7);
    }
}
