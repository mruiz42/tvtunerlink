//! Turning what the user typed into a tuner address, and the URL handling around it.
//!
//! The user types an IP, `host:port`, an `http://…` URL or a bracketed IPv6 address.
//! The tuner's lineup lists stream URLs on the tuner's *own* LAN address; [`Host::fix_url`]
//! rewrites them onto the typed host (keeping the stream port), so the app also works over
//! a VPN, NAT or port forwarding.

use std::net::Ipv6Addr;

/// Why an address the user typed was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AddrError {
    #[error("type the tuner's IP address (its label or your router lists it)")]
    Empty,
    #[error("only http:// addresses are supported")]
    Scheme,
    #[error("\"{0}\" isn't a valid host name or IP address")]
    BadHost(String),
    #[error("\"{0}\" isn't a valid port (1–65535)")]
    BadPort(String),
    #[error("\"{0}\" isn't a valid URL")]
    BadUrl(String),
}

/// A validated tuner address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    /// Host without port, IPv6 in brackets (`192.0.2.10`, `[2001:db8::1]`, `tuner.lan`).
    host: String,
    /// Host plus `:port` when one was typed.
    netloc: String,
}

/// Split `host:port`, `[v6]:port` or `host` into the host and the port text, if any.
pub fn split_host_port(netloc: &str) -> (&str, Option<&str>) {
    // Note: text after `]` that isn't `:port` is dropped here; inputs are checked with
    // [`bracket_tail_ok`] first.
    if let Some(rest) = netloc.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        let host = &netloc[..end + 2];
        let port = rest[end + 1..].strip_prefix(':');
        return (host, port);
    }
    match netloc.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h, Some(p)),
        _ => (netloc, None),
    }
}

/// For a bracketed IPv6 netloc, only `:port` (or nothing) may follow the `]`.
fn bracket_tail_ok(netloc: &str) -> bool {
    match netloc
        .strip_prefix('[')
        .and_then(|r| r.find(']').map(|e| &r[e + 1..]))
    {
        Some(tail) => tail.is_empty() || tail.starts_with(':'),
        None => true,
    }
}

fn valid_hostname(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn parse_port(p: &str) -> Result<u16, AddrError> {
    match p.parse::<u16>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(AddrError::BadPort(p.to_string())),
    }
}

impl Host {
    /// Parse and validate user input. Accepts `192.0.2.10`, `192.0.2.10:8080`,
    /// `http://tuner.lan/`, `[2001:db8::1]:80` and a bare `2001:db8::1`.
    pub fn parse(input: &str) -> Result<Host, AddrError> {
        let s = input.trim();
        if s.is_empty() {
            return Err(AddrError::Empty);
        }
        let s = match s.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
            Some(_) => return Err(AddrError::Scheme),
            None => s,
        };
        let netloc = s.split(['/', '?', '#']).next().unwrap_or(s);
        if netloc.is_empty() {
            return Err(AddrError::Empty);
        }
        // A bare IPv6 address (several colons, no brackets): bracket it.
        if !netloc.starts_with('[') && netloc.matches(':').count() > 1 {
            return match netloc.parse::<Ipv6Addr>() {
                Ok(_) => Ok(Host {
                    host: format!("[{netloc}]"),
                    netloc: format!("[{netloc}]"),
                }),
                Err(_) => Err(AddrError::BadHost(netloc.to_string())),
            };
        }
        if !bracket_tail_ok(netloc) {
            return Err(AddrError::BadHost(netloc.to_string()));
        }
        let (host, port) = split_host_port(netloc);
        if let Some(inner) = host.strip_prefix('[') {
            let inner = inner.trim_end_matches(']');
            if inner.parse::<Ipv6Addr>().is_err() {
                return Err(AddrError::BadHost(host.to_string()));
            }
        } else if !valid_hostname(host) {
            return Err(AddrError::BadHost(host.to_string()));
        }
        if let Some(p) = port {
            parse_port(p)?;
        }
        Ok(Host {
            host: host.to_ascii_lowercase(),
            netloc: netloc.to_ascii_lowercase(),
        })
    }

    /// `http://host[:port]`, the API base URL.
    pub fn base(&self) -> String {
        format!("http://{}", self.netloc)
    }

    /// The host without port (IPv6 in brackets).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// What the user typed, normalised: host plus `:port` if given. This is what gets saved.
    pub fn netloc(&self) -> &str {
        &self.netloc
    }

    /// Rewrite a stream URL from the lineup onto this host, keeping its port and path.
    pub fn fix_url(&self, url: &str) -> String {
        let Some((scheme, rest)) = url.split_once("://") else {
            return url.to_string();
        };
        let (netloc, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let port = split_host_port(netloc)
            .1
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        format!("{scheme}://{}{port}{path}", self.host)
    }
}

impl std::fmt::Display for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.netloc)
    }
}

/// An `http://` URL split into what a raw socket request needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpTarget {
    /// Host to connect to, without brackets (`::1`, `192.0.2.10`, `tuner.lan`).
    pub connect_host: String,
    pub port: u16,
    /// The `Host:` header value (brackets kept, port only when not 80).
    pub host_header: String,
    /// Path plus query, at least `/`.
    pub path: String,
}

/// Split an `http://` URL for [`crate::stream`]. Port defaults to 80.
pub fn parse_http_url(url: &str) -> Result<HttpTarget, AddrError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| AddrError::BadUrl(url.to_string()))?;
    let (netloc, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if !bracket_tail_ok(netloc) {
        return Err(AddrError::BadUrl(url.to_string()));
    }
    let (host, port) = split_host_port(netloc);
    if host.is_empty() {
        return Err(AddrError::BadUrl(url.to_string()));
    }
    let port = match port {
        Some(p) => parse_port(p)?,
        None => 80,
    };
    let connect_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let host_header = if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    if path.chars().any(|c| c.is_ascii_control() || c == ' ') {
        return Err(AddrError::BadUrl(url.to_string()));
    }
    Ok(HttpTarget {
        connect_host,
        port,
        host_header,
        path: path.to_string(),
    })
}

/// A guide number as the tuner uses it: `7`, `7.1`. Checked before it goes into a URL.
pub fn valid_guide_number(s: &str) -> bool {
    let mut parts = s.splitn(2, '.');
    let major = parts.next().unwrap_or("");
    let ok = |p: &str| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit());
    ok(major) && parts.next().is_none_or(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_stream_host_keeps_stream_port() {
        let h = Host::parse("192.0.2.10:8080").unwrap();
        assert_eq!(h.base(), "http://192.0.2.10:8080");
        assert_eq!(
            h.fix_url("http://198.51.100.50:5004/auto/v7.1"),
            "http://192.0.2.10:5004/auto/v7.1"
        );
    }

    #[test]
    fn accepts_scheme_and_ipv6() {
        assert_eq!(
            Host::parse("http://tuner.lan/").unwrap().base(),
            "http://tuner.lan"
        );
        let h = Host::parse("[2001:db8::1]:80").unwrap();
        assert_eq!(
            h.fix_url("http://192.0.2.4:5004/auto/v2"),
            "http://[2001:db8::1]:5004/auto/v2"
        );
        let bare = Host::parse(" 2001:db8::1 ").unwrap();
        assert_eq!(bare.base(), "http://[2001:db8::1]");
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Host::parse("  "), Err(AddrError::Empty));
        assert_eq!(Host::parse("https://192.0.2.1"), Err(AddrError::Scheme));
        assert!(matches!(
            Host::parse("192.0.2.1:0"),
            Err(AddrError::BadPort(_))
        ));
        assert!(matches!(
            Host::parse("192.0.2.1:99999"),
            Err(AddrError::BadPort(_))
        ));
        assert!(matches!(
            Host::parse("bad host"),
            Err(AddrError::BadHost(_))
        ));
        assert!(matches!(Host::parse("[zz::1]"), Err(AddrError::BadHost(_))));
        assert!(matches!(Host::parse("a..b"), Err(AddrError::BadHost(_))));
        assert!(matches!(Host::parse("1:2:3"), Err(AddrError::BadHost(_))));
        // Junk after the IPv6 bracket (B4): only `:port` may follow `]`.
        for bad in [
            "[2001:db8::1]8080",
            "[2001:db8::1]x",
            "http://[2001:db8::1]junk:80/",
        ] {
            assert!(
                matches!(
                    Host::parse(bad),
                    Err(AddrError::BadHost(_)) | Err(AddrError::BadPort(_))
                ),
                "{bad}"
            );
        }
        assert!(Host::parse("[2001:db8::1]:8080").is_ok());
        assert!(parse_http_url("http://[2001:db8::1]8080/auto/v1").is_err());
    }

    #[test]
    fn splits_urls_for_the_socket() {
        let t = parse_http_url("http://192.0.2.10:5004/auto/v7.1?duration=2").unwrap();
        assert_eq!(t.connect_host, "192.0.2.10");
        assert_eq!(t.port, 5004);
        assert_eq!(t.host_header, "192.0.2.10:5004");
        assert_eq!(t.path, "/auto/v7.1?duration=2");
        let v6 = parse_http_url("http://[2001:db8::1]/x").unwrap();
        assert_eq!((v6.connect_host.as_str(), v6.port), ("2001:db8::1", 80));
        assert_eq!(v6.host_header, "[2001:db8::1]");
        assert!(parse_http_url("https://x/").is_err());
        assert!(parse_http_url("http://x/a b").is_err());
    }

    #[test]
    fn guide_numbers() {
        for ok in ["7", "7.1", "123.45"] {
            assert!(valid_guide_number(ok), "{ok}");
        }
        for bad in ["", ".", "7.", ".1", "7.1.2", "a", "7 1", "+7", "7&x=1"] {
            assert!(!valid_guide_number(bad), "{bad}");
        }
    }
}
