//! Optional node-side client. Local accounts and playback work without an issuer.
pub mod link;
use crate::{
    auth,
    error::{ApiError, Result},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
fn secret() -> String {
    URL_SAFE_NO_PAD.encode(auth::random::<32>())
}
fn failure() -> ApiError {
    ApiError::new(503, "ACCOUNTS_UNAVAILABLE")
}
fn denied() -> ApiError {
    ApiError::new(403, "ACCESS_DENIED")
}
fn required<'a>(b: &'a Value, k: &str) -> Result<&'a str> {
    b[k].as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::invalid("Missing or invalid field."))
}
fn uuid(s: &str) -> Result<&str> {
    if uuid::Uuid::parse_str(s).is_ok_and(|v| v.to_string() == s) {
        Ok(s)
    } else {
        Err(ApiError::invalid("Invalid identifier."))
    }
}
fn opaque(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}
pub fn trusted_origin(value: &str) -> Result<String> {
    let url = url::Url::parse(value).map_err(|_| ApiError::invalid("Expected HTTPS origin."))?;
    let local = match url.host() {
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    };
    if (url.scheme() == "https" || url.scheme() == "http" && local)
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
    {
        return Ok(url.origin().ascii_serialization());
    }
    Err(ApiError::invalid(
        "Use an HTTPS origin without a path. Plain HTTP is only permitted on loopback.",
    ))
}

/// The protocol issuer stays stable when the public account UI has its own host.
/// A custom directory is single-origin unless the operator configures both ends.
pub fn web_origin(issuer: &str) -> Result<String> {
    let default = if issuer == "https://api.duomusic.net" {
        "https://web.duomusic.net"
    } else {
        issuer
    };
    let url = std::env::var("ACCOUNTS_WEB_ORIGIN")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let origin = trusted_origin(url.as_deref().unwrap_or(default))?;
    if issuer.starts_with("https://") && !origin.starts_with("https://") {
        return Err(ApiError::invalid("An HTTPS issuer needs an HTTPS portal."));
    }
    Ok(origin)
}
