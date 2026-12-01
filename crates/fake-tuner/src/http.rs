//! Just enough HTTP/1.1 for the fake tuner: read one request, write one response.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// One parsed request line.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// The raw query (after `?`), not decoded.
    pub query: String,
}

impl Request {
    /// Query parameters, %-decoded. A raw `+` stays `+` (the real tuner's web page sends
    /// `favorite=+7.1` unencoded), so `+` is *not* turned into a space.
    pub fn params(&self) -> Vec<(String, String)> {
        self.query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect()
    }

    pub fn param(&self, name: &str) -> Option<String> {
        self.params()
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Read the request head (up to 8 KB, 5 s). The body, if any, is ignored.
pub fn read_request(sock: &mut TcpStream) -> io::Result<Request> {
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 8192 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "head too long"));
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next().unwrap_or("");
    let mut parts = line.split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    Ok(Request {
        method,
        path: path.to_string(),
        query: query.to_string(),
    })
}

/// Write a complete response with `Connection: close`.
pub fn respond(
    sock: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    sock.write_all(head.as_bytes())?;
    sock.write_all(body)?;
    sock.flush()
}

pub fn json(sock: &mut TcpStream, value: &serde_json::Value) -> io::Result<()> {
    respond(
        sock,
        200,
        "OK",
        &[("Content-Type", "application/json".into())],
        value.to_string().as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_queries_keeping_plus() {
        let r = Request {
            method: "POST".into(),
            path: "/lineup.post".into(),
            query: "favorite=+7.1&x=%2B2.1&s=a%20b".into(),
        };
        assert_eq!(r.param("favorite").as_deref(), Some("+7.1"));
        assert_eq!(r.param("x").as_deref(), Some("+2.1"));
        assert_eq!(r.param("s").as_deref(), Some("a b"));
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }
}
