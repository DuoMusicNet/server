//! Optional module v1 operations. Never send a DuoMusic identity, a playback
//! URL, a user-supplied destination or private library paths to a module.
use super::{Method, Remote, Value, invalid, json, unavailable};
use crate::{
    auth::digest,
    error::{ApiError, Result},
    music_ref,
};

fn argument() -> ApiError {
    ApiError::invalid("Invalid module argument.")
}
fn label(s: &Value, max: usize) -> Result<&str> {
    s.as_str()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.chars().count() <= max
                && !s.chars().any(|c| c.is_control() && c != '\n')
        })
        .ok_or_else(invalid)
}

impl Remote {
    pub(in crate::catalog) fn binding(&self) -> String {
        digest(&format!("module:{}\0{}", self.id, self.origin))
    }
    async fn extension_post(&self, path: &str, payload: Value, limit: usize) -> Result<Value> {
        let _slot = self.permit().await?;
        let response = self
            .request(Method::POST, path)
            .timeout(self.timeout)
            .json(&payload)
            .send()
            .await
            .map_err(|_| unavailable())?;
        let raw = self
            .read_response(response, path, limit)
            .await?
            .ok_or_else(invalid)?;
        serde_json::from_slice::<Value>(&raw).map_err(|_| invalid())
    }
    pub(in crate::catalog) async fn invoke(&self, op: &str, b: &Value) -> Result<Value> {
        if !self.supports(op).await? {
            return Err(ApiError::missing());
        }
        let track = || self.raw(b["track"].as_str().ok_or_else(argument)?);
        match op {
            "metadata" => {
                let raw = self
                    .json(&format!("/metadata/tracks/{}", track()?), &[])
                    .await?;
                let mut out = json!({});
                let info = music_ref::song(&raw).map_err(|_| invalid())?;
                out["song"] = info;
                for k in ["composer", "lyricist", "producer", "label", "mood", "bio"] {
                    if let Some(value) = raw.get(k) {
                        out[k] = json!(label(value, if k == "bio" { 1800 } else { 240 })?);
                    }
                }
                Ok(out)
            }
            "translation" => {
                let language = b["language"]
                    .as_str()
                    .filter(|v| {
                        matches!(v.len(), 2 | 3 | 5)
                            && v.split_once('-').map_or_else(
                                || v.len() <= 3 && v.bytes().all(|c| c.is_ascii_alphabetic()),
                                |(a, b)| {
                                    a.len() == 2
                                        && b.len() == 2
                                        && a.bytes()
                                            .chain(b.bytes())
                                            .all(|c| c.is_ascii_alphabetic())
                                },
                            )
                    })
                    .ok_or_else(argument)?;
                let raw = self
                    .json(
                        &format!("/lyrics/{}/translation", track()?),
                        &[("language", language)],
                    )
                    .await?;
                let words = raw["lyrics"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 256 * 1024 && !s.contains('\0'))
                    .ok_or_else(invalid)?;
                Ok(json!({"lyrics":words,"language":language}))
            }
            "recommendations" => {
                let raw = self
                    .json("/recommendations", &[("seed", track()?), ("limit", "40")])
                    .await?;
                let tracks = self.models("tracks", &raw["tracks"], 40)?;
                Ok(json!({"tracks":tracks}))
            }
            "imports" => {
                let provider = b["provider"]
                    .as_str()
                    .filter(|s| {
                        matches!(
                            *s,
                            "spotify" | "deezer" | "appleMusic" | "musicbrainz" | "tidal"
                        )
                    })
                    .ok_or_else(argument)?;
                let id = b["id"]
                    .as_str()
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 120
                            && s.bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                            && !s.starts_with('.')
                    })
                    .ok_or_else(argument)?;
                let raw = self
                    .extension_post(
                        "/imports",
                        json!({"provider":provider,"id":id}),
                        2 * 1024 * 1024,
                    )
                    .await?;
                let tracks = music_ref::songs(&raw["tracks"], 1000).map_err(|_| invalid())?;
                Ok(json!({"name":label(&raw["name"],85)?,"tracks":tracks}))
            }
            _ => Err(argument()),
        }
    }

    /// The UUID is the node's persistent idempotency key. A restart can safely
    /// retry a submission that did not receive an acknowledgement.
    pub(in crate::catalog) async fn order(
        &self,
        id: &str,
        kind: &str,
        song: &Value,
        poll: bool,
    ) -> Result<Value> {
        if !self.supports("requests").await? {
            return Err(ApiError::missing());
        }
        let reply = if poll {
            self.json(&format!("/requests/{id}"), &[]).await?
        } else {
            self.extension_post(
                "/requests",
                json!({"id":id,"kind":kind,"song":music_ref::song(song)?}),
                4096,
            )
            .await?
        };
        if reply["id"] != id {
            return Err(invalid());
        }
        let mut out = json!({"status":reply["status"]});
        match reply["status"].as_str() {
            Some("processing" | "rejected") => (),
            Some("ready") => {
                let target = if kind == "album" {
                    "albumId"
                } else {
                    "trackId"
                };
                let key = self.full(&reply[target])?;
                let item = self
                    .detail(if kind == "album" { "albums" } else { "tracks" }, &key)
                    .await?;
                let correct = if kind == "album" {
                    music_ref::fold(item["title"].as_str().unwrap_or_default())
                        == music_ref::fold(song["title"].as_str().unwrap_or_default())
                        && music_ref::fold(item["artist"].as_str().unwrap_or_default())
                            == music_ref::fold(song["artist"].as_str().unwrap_or_default())
                } else {
                    crate::catalog::matching::matches(song, &item)
                };
                if !correct {
                    return Err(ApiError::new(409, "EDITION_REVIEW_REQUIRED"));
                }
                out["resource"] = json!(key);
            }
            _ => return Err(invalid()),
        }
        Ok(out)
    }
}
