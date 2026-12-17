//! DuoMusic v1. Wire constants, identity checks and the bounded request surface
//! shared by the self-hosted node and its remote clients. No network or storage I/O.
use http::Method;
use sha2::{Digest, Sha256};
pub const LEASE_TIME: i64 = 15 * 60 * 1000;
fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
pub mod direct {
    use super::digest;
    use std::net::Ipv4Addr;
    pub fn label(id: &str, pin: &str) -> String {
        digest(&format!("duomusic-direct-v1\0{id}\0{pin}"))[..32].to_owned()
    }

    pub fn public(ip: Ipv4Addr) -> bool {
        let [a, b, c, _] = ip.octets();
        !(ip.is_private()
            || ip.is_loopback()
            || ip.is_link_local()
            || ip.is_documentation()
            || ip.is_unspecified()
            || ip.is_broadcast()
            || a == 0
            || a >= 224
            || (a == 100 && (64..=127).contains(&b))
            || (a == 198 && (18..=19).contains(&b))
            || (a == 192 && ((b == 0 && c == 0) || (b == 88 && c == 99))))
    }

    pub fn lan_head(name: &str) -> bool {
        name.strip_prefix("lan-").is_some_and(|s| {
            s.len() == 16
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
        })
    }
}
pub mod uploads {
    pub const CHUNK_SIZE: usize = 1024 * 1024;
    use http::Method;
    pub enum Action<'a> {
        Start,
        Chunk(&'a str, u64),
        Cancel(&'a str),
    }
    pub fn action<'a>(method: &Method, path: &'a str) -> Option<Action<'a>> {
        if path == "uploads" && method == Method::POST {
            return Some(Action::Start);
        }
        let rest = path.strip_prefix("uploads/")?;
        let (id, offset) = rest
            .split_once('/')
            .map_or((rest, None), |(a, b)| (a, Some(b)));
        if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        match (method, offset) {
            (&Method::DELETE, None) => Some(Action::Cancel(id)),
            (&Method::PUT, Some(raw))
                if raw.len() <= 10 && raw.bytes().all(|c| c.is_ascii_digit()) =>
            {
                Some(Action::Chunk(id, raw.parse().ok()?))
            }
            _ => None,
        }
    }
}
pub fn valid_source(id: &str) -> bool {
    id != "all"
        && !id.is_empty()
        && id.len() <= 32
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub const PROTOCOL: &str = "doublemusic-h2-v1";
pub const MAX_STREAMS: u32 = 32;
pub const MAX_HEADERS: u32 = 32 * 1024;

/// Path=/, Secure and no Domain attribute on HTTPS. Browsers enforce this
/// prefix even when another music server shares the same DNS suffix.
pub fn cookie_name(server: &str, secure: bool) -> String {
    let prefix = if secure { "__Host-" } else { "" };
    format!("{prefix}doublemusic_relay_{}", &digest(server)[..20])
}

/// Applied on both sides. The second boundary also has its own authentication
/// scope, so a proxy cannot elevate an ordinary account to local administrator.
pub fn permits(method: &Method, path: &str) -> bool {
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains('\\')
        || path.split('/').any(|p| matches!(p, "." | ".."))
    {
        return false;
    }
    if method == Method::CONNECT {
        return path == "/api/v1/connect";
    }
    if !path.starts_with("/api/") {
        return matches!(*method, Method::GET | Method::HEAD) && !path.starts_with("/v1/");
    }
    let Some(relative) = path.strip_prefix("/api/v1") else {
        return false;
    };
    match relative {
        "/playback/sessions" | "/activity" | "/dj" => matches!(*method, Method::GET | Method::POST),
        p if p.starts_with("/owner/") => owner_action(method, &p[7..]),
        ""
        | "/"
        | "/auth/me"
        | "/playback/resume"
        | "/sources"
        | "/providers"
        | "/openapi.json"
        | "/modules/openapi.json"
        | "/connect" => method == Method::GET,
        "/auth/exchange" | "/auth/logout" | "/playback" | "/playback/output" => {
            method == Method::POST
        }
        "/catalog/resolve" => method == Method::POST,
        p if p.starts_with("/catalog/")
            || p.starts_with("/audio/")
            || p.starts_with("/lyrics/") =>
        {
            matches!(*method, Method::GET | Method::HEAD)
        }
        p if p == "/library"
            || p.starts_with("/library/")
            || p == "/following"
            || p.starts_with("/following/") =>
        {
            matches!(
                *method,
                Method::GET | Method::POST | Method::PUT | Method::DELETE | Method::PATCH
            )
        }
        _ => false,
    }
}
/// Narrow operations distinct from the local administration surface. Every
/// operation also requires the active owner's grant on the music server.
pub fn owner_action(method: &Method, action: &str) -> bool {
    if uploads::action(method, action).is_some() {
        return true;
    }
    match action {
        "overview" | "members" | "folders" | "listening" | "operations" => method == Method::GET,
        "plugins" | "requests" | "maintenance" => matches!(*method, Method::GET | Method::POST),
        "sources/probe" | "metadata" | "relocation" => method == Method::POST,
        "ai/models" => method == Method::GET,
        "ai" | "playback-policy" => matches!(*method, Method::GET | Method::PUT),
        "invitations" | "link/sync" | "scan" | "stop-session" => method == Method::POST,
        "server" => method == Method::PATCH,
        "cache" => method == Method::DELETE,
        "sources" => matches!(*method, Method::GET | Method::POST),
        value if value.starts_with("sources/") && valid_source(&value[8..]) => {
            matches!(*method, Method::PATCH | Method::DELETE)
        }
        value if value.starts_with("members/") && uuid::Uuid::parse_str(&value[8..]).is_ok() => {
            matches!(*method, Method::PATCH | Method::DELETE)
        }
        _ => false,
    }
}

/// One unique browser origin per *binding*. Relinking the same server gives
/// it a new cookie/storage boundary, including after an ownership change.
pub fn public_origin(domain: &str, server: &str, key_hash: &str) -> String {
    let label = digest(&format!("doublemusic-route-v1\0{server}\0{key_hash}"));
    let scheme = if domain.starts_with("localhost:") {
        "http"
    } else {
        "https"
    };
    format!("{scheme}://m{}.{domain}", &label[..24])
}

pub fn validate_endpoint(value: &str, accounts: &str, server: &str, key_hash: &str) -> bool {
    let Some((_, tail)) = value.split_once("://") else {
        return false;
    };
    let Some((_, domain)) = tail.split_once('.') else {
        return false;
    };
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    value != accounts
        && url.origin().ascii_serialization() == value
        && (url.scheme() == "https"
            || (accounts.starts_with("http://") && domain.starts_with("localhost:")))
        && value == public_origin(domain, server, key_hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_verified_binding_can_select_a_gateway() {
        let hub = "https://accounts.example.org";
        let a = public_origin("music.example.org", "one", "key");
        assert!(validate_endpoint(&a, hub, "one", "key"));
        assert!(!validate_endpoint(&a, hub, "two", "key"));
        assert!(!validate_endpoint(&a, hub, "one", "changed"));
        assert!(!validate_endpoint(
            &(a.clone() + "/path"),
            hub,
            "one",
            "key"
        ));
        assert!(!validate_endpoint(
            &a.replace("https:", "http:"),
            hub,
            "one",
            "key"
        ));
        assert!(!validate_endpoint(
            &public_origin("localhost:5000", "one", "key"),
            hub,
            "one",
            "key"
        ));
    }
    #[test]
    fn remote_access_is_limited_to_the_music_interface() {
        for path in [
            "/api/v1/setup",
            "/api/v1/admin/users",
            "/api/v1/admin/scan",
            "/api/v1/admin/sources",
            "/api/v1/auth/login",
            "/api/v1/auth/password",
            "/v1/nodes/relay",
            "//other.test",
            "http://other.test",
            "/api/v1/other",
        ] {
            for m in [Method::GET, Method::POST, Method::DELETE, Method::CONNECT] {
                assert!(!permits(&m, path));
            }
        }
        assert!(permits(&Method::GET, "/api/v1/audio/local%3A1"));
        assert!(permits(&Method::CONNECT, "/api/v1/connect"));
        assert!(permits(&Method::POST, "/api/v1/auth/exchange"));
    }
}
