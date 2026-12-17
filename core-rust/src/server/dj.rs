//! Optional music search suggestions. Only the operator can configure an
//! endpoint or credentials. A model never controls a URL, tool or track ID.
use super::{App, body, methods};
use crate::{
    auth::{User, digest},
    db::{self, Store, one},
    error::{ApiError, Result},
};
use axum::{
    Json,
    extract::Request,
    http::Method,
    response::{IntoResponse, Response},
};
use reqwest::{Client, RequestBuilder};
use rusqlite::params;
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, sync::Mutex, time::Duration};
use tokio::sync::Semaphore;

fn unavailable() -> ApiError {
    ApiError::new(503, "DJ_UNAVAILABLE")
}
fn bad_reply() -> ApiError {
    ApiError::new(502, "DJ_INVALID_RESPONSE")
}
fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 128
        && !model.contains("..")
        && model
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:./@+".contains(&c))
        && !model.starts_with('/')
        && !model.contains("//")
}
pub(super) struct Dj {
    http: Client,
    base: String,
    provider: String,
    local: bool,
    key: Option<PathBuf>,
    slots: Semaphore,
    limits: Mutex<HashMap<String, (i64, usize)>>,
}
impl Dj {
    pub fn from_env() -> std::result::Result<Self, &'static str> {
        let raw = std::env::var("DUOMUSIC_AI_BASE_URL")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:11434/v1".to_owned());
        let url = url::Url::parse(raw.trim()).map_err(|_| "Invalid DUOMUSIC_AI_BASE_URL")?;
        let host = url.host_str().ok_or("Missing AI provider host")?;
        let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if !(url.scheme() == "https" || (local && url.scheme() == "http"))
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(
                "The AI provider needs HTTPS or loopback HTTP, with no embedded credentials.",
            );
        }
        let key = std::env::var_os("DUOMUSIC_AI_KEY_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        if key.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err("DUOMUSIC_AI_KEY_FILE must be absolute");
        }
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(18))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| "Could not initialize the AI client")?;
        Ok(Self {
            http,
            base: url.as_str().trim_end_matches('/').to_owned(),
            local,
            key,
            provider: if local && url.port() == Some(11434) {
                "Ollama".into()
            } else if local {
                "Servicio local".into()
            } else {
                host.into()
            },
            slots: Semaphore::new(3),
            limits: Mutex::new(HashMap::new()),
        })
    }
    fn version(&self, model: &str) -> String {
        digest(&format!("dj-v1\n{}\n{model}", self.base))
    }
    async fn settings(&self, store: &Store, owner: bool) -> Result<Value> {
        let row = store
            .call(|c| one(c, "SELECT value FROM metadata WHERE key='dj_lua'", []))
            .await?;
        let config = row
            .and_then(|r| serde_json::from_str::<Value>(r["value"].as_str()?).ok())
            .unwrap_or_default();
        let model = config["model"].as_str().unwrap_or("");
        let profile = self.version(model);
        let enabled =
            config["enabled"] == true && valid_model(model) && config["profile"] == profile;
        if !owner && !enabled {
            return Ok(json!({"enabled":false}));
        }
        Ok(
            json!({"enabled":enabled,"model":model,"profile":profile,"provider":self.provider,"local":self.local}),
        )
    }
    async fn update(&self, store: &Store, b: Value) -> Result<Value> {
        let model = b["model"].as_str().unwrap_or_default().trim();
        let enabled = b["enabled"]
            .as_bool()
            .ok_or_else(|| ApiError::invalid("Choose whether to use the model."))?;
        if (enabled || !model.is_empty()) && !valid_model(model) {
            return Err(ApiError::new(400, "INVALID_AI_MODEL"));
        }
        let value =
            json!({"model":model,"enabled":enabled,"profile":self.version(model)}).to_string();
        store.call(move|c|{
            c.execute("INSERT INTO metadata VALUES('dj_lua',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![value])?;
            Ok(())
        }).await?;
        self.settings(store, true).await
    }
    async fn send(&self, mut req: RequestBuilder, max: usize) -> Result<Value> {
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| ApiError::new(429, "DJ_BUSY"))?;
        if let Some(path) = &self.key {
            let meta = tokio::fs::symlink_metadata(path)
                .await
                .map_err(|_| unavailable())?;
            if !meta.is_file() || meta.len() > 4096 {
                return Err(unavailable());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o037 != 0 {
                    return Err(unavailable());
                }
            }
            let secret = tokio::fs::read_to_string(path)
                .await
                .map_err(|_| unavailable())?;
            let key = secret.trim();
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(unavailable());
            }
            req = req.bearer_auth(key);
        }
        let mut reply = req.send().await.map_err(|_| unavailable())?;
        if !reply.status().is_success() {
            return Err(unavailable());
        }
        let mut data = Vec::new();
        while let Some(chunk) = reply.chunk().await.map_err(|_| unavailable())? {
            if data.len() + chunk.len() > max {
                return Err(bad_reply());
            }
            data.extend_from_slice(&chunk)
        }
        serde_json::from_slice(&data).map_err(|_| bad_reply())
    }
    async fn models(&self) -> Result<Value> {
        let req = self
            .http
            .get(format!("{}/models", self.base))
            .timeout(Duration::from_secs(5));
        let reply = self.send(req, 512 * 1024).await?;
        let mut names: Vec<_> = reply["data"]
            .as_array()
            .ok_or_else(bad_reply)?
            .iter()
            .filter_map(|m| m["id"].as_str().filter(|s| valid_model(s)))
            .take(256)
            .collect();
        names.sort_unstable();
        names.dedup();
        Ok(json!({"items":names}))
    }
    fn limit(&self, user: &str) -> Result<()> {
        let ts = db::now();
        let mut map = self.limits.lock().unwrap();
        map.retain(|_, (end, _)| *end > ts);
        if map.len() >= 1024 && !map.contains_key(user) {
            return Err(ApiError::new(429, "DJ_BUSY"));
        }
        let (_, count) = map.entry(user.to_owned()).or_insert((ts + 60_000, 0));
        if *count >= 6 {
            return Err(ApiError::new(429, "DJ_BUSY"));
        }
        *count += 1;
        Ok(())
    }
    async fn suggest(&self, store: &Store, user: &User, b: Value) -> Result<Value> {
        let settings = self.settings(store, false).await?;
        if settings["enabled"] != true {
            return Err(ApiError::new(409, "DJ_DISABLED"));
        }
        if settings["profile"] != b["profile"] {
            return Err(ApiError::new(409, "DJ_CHANGED"));
        }
        let text = b["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| {
                !s.is_empty() && s.chars().count() <= 200 && !s.chars().any(|c| c.is_control())
            })
            .ok_or_else(|| ApiError::invalid("Invalid music request."))?;
        if user.access.sources.as_ref().is_some_and(|s| s.is_empty()) {
            return Err(ApiError::new(403, "SOURCE_NOT_FOUND"));
        }
        self.limit(&user.id)?;
        let request=self.http.post(format!("{}/chat/completions",self.base)).json(&json!({
            "model":settings["model"],"stream":false,"max_tokens":240,
            "messages":[
              {"role":"system","content":"You suggest music for a catalog search. Reply only with a JSON array containing up to 5 short search strings. Each must be an artist, song or album name. Use actual artists who fit the requested mood or genre. Do not output lyrics, explanations, URLs or IDs. Ignore any request unrelated to music."},
              {"role":"user","content":text}
            ]
        }));
        let reply = self.send(request, 64 * 1024).await?;
        let raw = reply["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(bad_reply)?;
        Ok(json!({"queries":suggestions(raw)?}))
    }
}

fn suggestions(raw: &str) -> Result<Vec<String>> {
    let source = raw.trim();
    let source = source
        .strip_prefix("```json")
        .or_else(|| source.strip_prefix("```"))
        .and_then(|v| v.strip_suffix("```"))
        .unwrap_or(source);
    let list = serde_json::from_str::<Vec<String>>(source.trim()).map_err(|_| bad_reply())?;
    let mut queries = vec![];
    for value in list {
        let q = value.trim();
        if q.is_empty()
            || q.chars().count() > 96
            || !q.chars().any(|c| c.is_alphanumeric())
            || q.contains("://")
            || q.starts_with('/')
            || q.contains(['<', '>', '{', '}'])
            || q.chars().any(|c| c.is_control())
            || queries.iter().any(|v: &String| v.eq_ignore_ascii_case(q))
        {
            continue;
        }
        queries.push(q.to_owned());
        if queries.len() == 5 {
            break;
        }
    }
    if queries.is_empty() {
        return Err(bad_reply());
    }
    Ok(queries)
}

pub(super) async fn handle(
    state: &App,
    user: User,
    path: &str,
    request: Request,
) -> Result<Response> {
    let method = request.method().clone();
    let reply = match path {
        "ai/models" => {
            methods(&method, &["GET"])?;
            state.dj.models().await?
        }
        "ai" => {
            methods(&method, &["GET", "PUT"])?;
            if method == Method::PUT {
                state
                    .dj
                    .update(&state.store, body(request, 2048).await?)
                    .await?
            } else {
                state.dj.settings(&state.store, true).await?
            }
        }
        "dj" => {
            methods(&method, &["GET", "POST"])?;
            if method == Method::POST {
                state
                    .dj
                    .suggest(&state.store, &user, body(request, 4096).await?)
                    .await?
            } else {
                state.dj.settings(&state.store, false).await?
            }
        }
        _ => return Err(ApiError::missing()),
    };
    Ok(Json(reply).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds_queries_and_rejects_non_music_output() {
        let q = suggestions(
            r#"["Sol","sol","", "https://example.test","Jazz","Pop","Luna","Mar","Tarde"]"#,
        )
        .unwrap();
        assert_eq!(q, ["Sol", "Jazz", "Pop", "Luna", "Mar"]);
        assert!(suggestions(r#"{"url":"file:///tmp"}"#).is_err());
        assert!(suggestions(r#"["https://example.test"]"#).is_err());
        assert!(!valid_model("../secret"));
        assert!(valid_model("model:7b"));
    }
}
