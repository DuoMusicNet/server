//! Public musical references are rebuilt from an allow-list. A locator for
//! an audio stream, a module's opaque ID or a token must never cross libraries.
use crate::{
    auth::digest,
    error::{ApiError, Result},
};
use serde_json::{Value, json};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

pub(crate) fn fold(s: &str) -> String {
    s.nfkd()
        .filter(|ch| !is_combining_mark(*ch))
        .flat_map(char::to_lowercase)
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
pub(crate) fn valid_mbid(input: &str) -> Option<String> {
    uuid::Uuid::parse_str(input)
        .ok()
        .filter(|v| !v.is_nil())
        .map(|v| v.to_string())
}
pub(crate) fn valid_isrc(input: &str) -> Option<String> {
    let s = input.trim().replace('-', "").to_ascii_uppercase();
    (s.len() == 12
        && s.is_ascii()
        && s[..2].bytes().all(|v| v.is_ascii_alphabetic())
        && s[2..5].bytes().all(|v| v.is_ascii_alphanumeric())
        && s[5..].bytes().all(|v| v.is_ascii_digit()))
    .then_some(s)
}
fn label(v: &Value, key: &str, limit: usize, required: bool) -> Result<String> {
    let s = v[key].as_str().unwrap_or("").trim();
    if required && s.is_empty()
        || s.chars().count() > limit
        || s.chars().any(|c| c.is_control())
        || s.contains("://")
        || s.starts_with('/')
        || s.contains("\\\\")
    {
        return Err(ApiError::new(400, "INVALID_MUSIC_REFERENCE"));
    }
    Ok(s.nfc().collect())
}
pub(crate) fn provider_ids(v: &Value, entry: &mut Value) {
    for provider in ["deezer", "spotify", "appleMusic"] {
        if let Some(id) = v["externalIds"][provider].as_str().filter(|s| {
            !s.is_empty() && s.len() <= 32 && s.bytes().all(|v| v.is_ascii_alphanumeric())
        }) {
            entry["externalIds"][provider] = json!(id)
        }
    }
}
pub(crate) fn song(v: &Value) -> Result<Value> {
    let title = label(v, "title", 240, true)?;
    let artist = label(v, "artist", 220, false)?;
    let album = label(v, "album", 220, false)?;
    let duration = v["duration"]
        .as_f64()
        .or_else(|| v["durationSec"].as_f64())
        .unwrap_or_default();
    if !(0.0..=86400.).contains(&duration) {
        return Err(ApiError::new(400, "INVALID_MUSIC_REFERENCE"));
    }
    let mut entry = json!({"title":title,"artist":artist,"album":album,"duration":duration,"explicit":v["explicit"]==true});
    for field in ["recordingId", "releaseId", "artistMbid"] {
        if let Some(id) = v[field].as_str().and_then(valid_mbid) {
            entry[field] = json!(id)
        }
    }
    if let Some(code) = v["isrc"].as_str().and_then(valid_isrc) {
        entry["isrc"] = json!(code)
    }
    provider_ids(v, &mut entry);
    if let Some(year) = v["year"].as_u64().filter(|n| (1000..=2999).contains(n)) {
        entry["year"] = json!(year)
    }
    for field in ["genre", "edition"] {
        let text = label(v, field, 100, false)?;
        if !text.is_empty() {
            entry[field] = json!(text)
        }
    }
    let identity = if let Some(id) = entry["recordingId"].as_str() {
        format!("mb:{id}")
    } else if let Some(id) = entry["isrc"].as_str() {
        format!("isrc:{id}")
    } else {
        format!(
            "label:{}\0{}\0{}\0{}",
            fold(&artist),
            fold(&title),
            fold(&album),
            duration.round() as u32
        )
    };
    entry["key"] = json!(&digest(&identity)[..32]);
    Ok(entry)
}
pub(crate) fn songs(input: &Value, max: usize) -> Result<Vec<Value>> {
    let values = input
        .as_array()
        .ok_or_else(|| ApiError::invalid("Expected tracks"))?;
    if values.len() > max {
        return Err(ApiError::limit());
    }
    values.iter().map(song).collect()
}
#[cfg(test)]
mod tests {
    #[test]
    fn catalog_metadata_only() {
        let v=super::song(&serde_json::json!({"title":"Mar","artist":"Sol","streamUrl":"https://hidden/file","token":"hidden","id":"secret:t_123","isrc":"ES-ABC-25-12345","coverUrl":"/private","externalIds":{"deezer":"123","source":"private"}})).unwrap();
        assert_eq!(v["isrc"], "ESABC2512345");
        assert_eq!(v["externalIds"]["deezer"], "123");
        for token in [
            "hidden",
            "private",
            "secret",
            "streamUrl",
            "token",
            "coverUrl",
        ] {
            assert!(!v.to_string().contains(token))
        }
        assert_eq!(super::fold("  ALbÚM — del Sur "), "album del sur");
        assert!(super::valid_isrc("GB ☁").is_none());
    }
}
