//! A store entry installs a versioned connection to a separately deployed
//! service. Catalogs cannot execute code, extend ADDON_ORIGINS or read secrets.
use super::{
    ApiError, Arc, Method, Registry, Result, Value, blocked, invalid, json, normalized_origin,
    valid_source,
};
use crate::auth::digest;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use ed25519_dalek::{Signature, VerifyingKey};
use std::{collections::HashSet, env, fs, path::Path};

fn read(path: &Path) -> Result<(Value, bool)> {
    let meta = path.symlink_metadata().map_err(|_| invalid())?;
    if !path.is_absolute() || !meta.is_file() || meta.len() > 262144 {
        return Err(invalid());
    }
    let body: Value =
        serde_json::from_slice(&fs::read(path).map_err(|_| invalid())?).map_err(|_| invalid())?;
    let keys = env::var("DUOMUSIC_PLUGIN_KEYS").unwrap_or_default();
    if body.get("payload").is_none() && keys.is_empty() {
        return Ok((body, false));
    }
    let raw = BASE64
        .decode(body["payload"].as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let sig = BASE64
        .decode(body["signature"].as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let sig = Signature::from_slice(&sig).map_err(|_| invalid())?;
    let trusted = keys
        .split(',')
        .filter_map(|s| BASE64.decode(s.trim()).ok())
        .filter_map(|b| VerifyingKey::from_bytes(b.as_slice().try_into().ok()?).ok())
        .any(|k| k.verify_strict(&raw, &sig).is_ok());
    if !trusted {
        return Err(blocked());
    }
    Ok((serde_json::from_slice(&raw).map_err(|_| invalid())?, true))
}
fn clean(v: &Value, max: usize) -> Result<&str> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control))
        .ok_or_else(invalid)
}
fn catalog(origins: &[String]) -> Value {
    let mut items = vec![];
    let mut errors = 0;
    let mut ids = HashSet::new();
    if let Some(paths) = env::var_os("DUOMUSIC_PLUGIN_CATALOGS") {
        for path in env::split_paths(&paths)
            .filter(|p| !p.as_os_str().is_empty())
            .take(16)
        {
            let mut add = || -> Result<()> {
                let (d, signed) = read(&path)?;
                let repository = clean(&d["name"], 80)?;
                if d["version"] != 1 {
                    return Err(invalid());
                }
                let entries = d["plugins"]
                    .as_array()
                    .filter(|v| v.len() <= 64)
                    .ok_or_else(invalid)?;
                let mut next = Vec::new();
                for item in entries {
                    let id = clean(&item["id"], 32)?;
                    let name = clean(&item["name"], 80)?;
                    let version = clean(&item["version"], 40)?;
                    let origin =
                        normalized_origin(clean(&item["origin"], 512)?).ok_or_else(invalid)?;
                    if !valid_source(id)
                        || id == "local"
                        || !version
                            .bytes()
                            .all(|v| v.is_ascii_alphanumeric() || b".-_".contains(&v))
                    {
                        return Err(invalid());
                    }
                    if !origins.contains(&origin) {
                        continue;
                    }
                    let description = clean(&item["description"], 360)?;
                    let icon = match item["icon"].as_str() {
                        Some("radio") => "radio",
                        Some("album") => "album",
                        Some("note") => "note",
                        _ => "link",
                    };
                    let mut caps = vec![];
                    for field in ["browse", "search", "artwork", "audio", "lyrics", "download"]
                        .into_iter()
                        .chain(crate::catalog::remote::EXTENSIONS)
                    {
                        if item["capabilities"][field] == true {
                            caps.push(field)
                        }
                    }
                    if caps.is_empty() {
                        return Err(invalid());
                    }
                    let revision = digest(&json!([repository, item]).to_string());
                    next.push(json!({"id":id,"name":name,"version":version,"description":description,
                        "origin":origin,"repository":repository,"signed":signed,"icon":icon,"permissions":caps,
                        "revision":revision,"timeoutMs":item["timeoutMs"].as_u64().unwrap_or(10000).clamp(250,15000)}))
                }
                for v in next {
                    if ids.insert(v["id"].to_string()) {
                        items.push(v)
                    }
                }
                Ok(())
            };
            if add().is_err() {
                errors += 1
            }
        }
    }
    json!({"items":items,"invalidRepositories":errors})
}

impl Registry {
    pub async fn plugins(self: &Arc<Self>, actor: String, change: Option<Value>) -> Result<Value> {
        let origins = self.policy.origins.clone();
        let data = tokio::task::spawn_blocking(move || catalog(&origins))
            .await
            .map_err(|_| invalid())?;
        let Some(b) = change else { return Ok(data) };
        let pkg = data["items"]
            .as_array()
            .and_then(|a| a.iter().find(|e| e["revision"] == b["package"]))
            .ok_or_else(invalid)?;
        let id = clean(&pkg["id"], 32)?;
        let name = clean(&pkg["name"], 80)?;
        let origin = clean(&pkg["origin"], 512)?;
        let snapshot = self.snapshot();
        if b["revision"] != snapshot.revision {
            return Err(super::conflict());
        }
        let existing = snapshot.prefs.modules.get(id);
        if existing.is_some_and(|m| m.origin != origin) {
            return Err(blocked());
        }
        let mut fields = json!({"name":name,"revision":b["revision"],"timeoutMs":pkg["timeoutMs"]});
        let mut probe = json!({});
        if let Some(module) = existing {
            // Use the active secret internally to probe the proposed manifest,
            // even if its old capability approval has just become stale.
            probe["id"] = json!(id);
            probe["token"] = json!(module.token);
            if module
                .package
                .as_ref()
                .is_none_or(|v| v["repository"] != pkg["repository"])
            {
                return Err(blocked());
            }
        } else {
            let token = clean(&b["token"], 512)?;
            fields["type"] = json!("http");
            fields["id"] = json!(id);
            fields["origin"] = json!(origin);
            fields["token"] = json!(token);
            probe = json!({"origin":origin,"token":token});
        }
        let info = self.probe(&probe).await?;
        let permissions = pkg["permissions"].as_array().ok_or_else(invalid)?;
        if permissions
            .iter()
            .any(|key| key.as_str().is_none_or(|k| info["capabilities"][k] != true))
        {
            return Err(ApiError::new(409, "PLUGIN_CAPABILITIES_CHANGED"));
        }
        for (cap, on) in info["capabilities"].as_object().ok_or_else(invalid)? {
            if (*on == true) != permissions.iter().any(|k| k == cap) {
                return Err(ApiError::new(409, "PLUGIN_CAPABILITIES_CHANGED"));
            }
        }
        let destination = existing.map(|_| id.to_owned());
        let manager = self.clone();
        let package = json!({"version":pkg["version"],"repository":pkg["repository"],"revision":pkg["revision"],"permissions":pkg["permissions"],"signed":pkg["signed"]});
        let method = if destination.is_some() {
            Method::PATCH
        } else {
            Method::POST
        };
        tokio::spawn(async move {
            manager
                .apply(actor, method, destination, fields, Some(package))
                .await
        })
        .await
        .map_err(|_| invalid())?
    }
}
