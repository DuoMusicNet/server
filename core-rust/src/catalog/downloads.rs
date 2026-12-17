//! Managed exports reuse the exact same stream, authorization and range
//! implementation as playback. Only the server chooses a download filename.
use crate::error::{ApiError, Result};
use axum::{
    http::{HeaderValue, header},
    response::Response,
};
use serde_json::Value;

pub(crate) fn requested(query: Option<&str>) -> Result<bool> {
    let mut download = None;
    for (_, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(k, _)| k == "download")
    {
        if download.is_some() {
            return Err(ApiError::invalid("Duplicate download option."));
        }
        download = Some(match value.as_ref() {
            "1" => true,
            "0" => false,
            _ => return Err(ApiError::invalid("Use download=1 for managed exports.")),
        });
    }
    Ok(download.unwrap_or_default())
}

fn extension(content_type: &str) -> &'static str {
    match content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/x-m4a" | "video/mp4" => "m4a",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/aac" | "audio/aacp" => "aac",
        "audio/ogg" | "application/ogg" => "ogg",
        "audio/opus" => "opus",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/aiff" | "audio/x-aiff" => "aiff",
        "audio/x-ms-wma" => "wma",
        "audio/x-ape" => "ape",
        "audio/x-wavpack" => "wv",
        "audio/webm" => "webm",
        _ => "audio",
    }
}

fn filename(track: &Value, id: &str, content_type: &str) -> String {
    let title = track["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let artist = track["artist"].as_str().unwrap_or("").trim();
    let mut name = String::new();
    for c in artist
        .chars()
        .chain(if artist.is_empty() { "" } else { " - " }.chars())
        .chain(title.chars())
    {
        if c.is_control() || matches!(c,'\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            continue;
        }
        if name.len() + c.len_utf8() > 180 {
            break;
        }
        name.push(if "/\\:*?\"<>|".contains(c) { '_' } else { c });
    }
    let stem = name.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let stem = if stem.is_empty() { "DuoMusic" } else { stem };
    let ext = extension(content_type);
    let mut escaped = String::with_capacity(stem.len());
    for byte in stem.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
            escaped.push(byte as char);
        } else {
            use std::fmt::Write;
            write!(escaped, "%{byte:02X}").unwrap();
        }
    }
    format!("attachment; filename=\"DuoMusic.{ext}\"; filename*=UTF-8''{escaped}.{ext}")
}

pub(super) fn attachment(reply: &mut Response, id: &str, track: &Value) -> Result<()> {
    if reply.status().is_success() {
        let h = reply.headers_mut();
        let kind = h
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let value = HeaderValue::from_str(&filename(track, id, kind))
            .map_err(|_| ApiError::invalid("Invalid download name."))?;
        h.insert(header::CONTENT_DISPOSITION, value);
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn bounded_encoded_names_and_unambiguous_download_intent() {
        let name = filename(
            &json!({"artist":"Björk","title":"../a\r\n\"song\".exe\u{202e}"}),
            "id",
            "audio/flac",
        );
        assert!(name.ends_with("Bj%C3%B6rk%20-%20.._a_song_.exe.flac"));
        assert!(!name.contains('/'));
        assert!(filename(&json!({"title":"日".repeat(900)}), "id", "audio/mp4").len() < 640);
        assert!(requested(Some("download=1")).unwrap());
        assert!(!requested(Some("download=0")).unwrap());
        for q in [
            "download=yes",
            "download=1&download=0",
            "download=&quality=original",
        ] {
            assert!(requested(Some(q)).is_err());
        }
    }
}
