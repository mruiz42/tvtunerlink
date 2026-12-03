//! SiliconDust's program guide: gzip XMLTV from `api.hdhomerun.com`, plus a tiny parser.
//!
//! No account is about three days of listings. The paid 14-day guide is not used. Fetch
//! failures stay in this module — live TV must keep working when the guide is down.

use std::io::{Read, Write};
use std::time::{Duration, SystemTime};

use flate2::read::GzDecoder;

/// Refresh the on-disk copy only after this long. The token rotates, but the listings
/// don't, and the app is often opened more than once a day.
pub const MAX_AGE: Duration = Duration::from_secs(12 * 60 * 60);

const GUIDE_HOST: &str = "https://api.hdhomerun.com/api/xmltv";

/// Why a guide download failed. The UI shows it and leaves the channel list alone.
#[derive(Debug, thiserror::Error)]
pub enum GuideError {
    #[error("the guide server didn't answer ({0})")]
    Net(String),
    #[error("the guide server answered {0}")]
    Status(u16),
    #[error("couldn't read the guide ({0})")]
    Read(String),
}

/// One station in the XMLTV file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideChannel {
    pub id: String,
    pub names: Vec<String>,
}

impl GuideChannel {
    /// HDHomeRun puts the guide number in the channel id or in a display name
    /// (`7.1` or `7.1 KTVU`).
    pub fn matches(&self, guide_number: &str) -> bool {
        if self.id == guide_number {
            return true;
        }
        self.names
            .iter()
            .any(|n| n == guide_number || n.split_whitespace().next() == Some(guide_number))
    }
}

/// One programme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub channel_id: String,
    pub title: String,
    /// Unix seconds, UTC.
    pub start: i64,
    pub stop: i64,
}

/// Parsed XMLTV.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Guide {
    pub channels: Vec<GuideChannel>,
    pub programs: Vec<Program>,
}

impl Guide {
    pub fn for_number(&self, guide_number: &str) -> Vec<&Program> {
        let ids: Vec<&str> = self
            .channels
            .iter()
            .filter(|c| c.matches(guide_number))
            .map(|c| c.id.as_str())
            .collect();
        let mut list: Vec<&Program> = self
            .programs
            .iter()
            .filter(|p| ids.iter().any(|id| *id == p.channel_id) || p.channel_id == guide_number)
            .collect();
        list.sort_by_key(|p| p.start);
        list
    }

    /// The programme on now, if the listings cover this channel.
    pub fn on_now(&self, guide_number: &str, now: i64) -> Option<&Program> {
        self.for_number(guide_number)
            .into_iter()
            .filter(|p| p.start <= now && now < p.stop)
            .max_by_key(|p| p.start)
    }

    /// On now, then what's next. Capped so the window stays a list, not a grid.
    pub fn upcoming(&self, guide_number: &str, now: i64, limit: usize) -> Vec<&Program> {
        self.for_number(guide_number)
            .into_iter()
            .filter(|p| p.stop > now)
            .take(limit)
            .collect()
    }

    /// Programmes that overlap `[start, end)`.
    pub fn covering(&self, guide_number: &str, start: i64, end: i64) -> Vec<&Program> {
        self.for_number(guide_number)
            .into_iter()
            .filter(|p| p.start < end && p.stop > start)
            .collect()
    }
}

/// `true` when `modified` is missing or older than [`MAX_AGE`].
pub fn cache_is_stale(modified: Option<SystemTime>, now: SystemTime) -> bool {
    let Some(modified) = modified else {
        return true;
    };
    now.duration_since(modified)
        .map(|age| age > MAX_AGE)
        .unwrap_or(true)
}

/// `https://api.hdhomerun.com/api/xmltv?DeviceAuth=…` with the token query-encoded.
pub fn xmltv_url(device_auth: &str) -> String {
    format!("{GUIDE_HOST}?DeviceAuth={}", query_encode(device_auth))
}

/// Download and gunzip the guide. Blocking; call off the UI thread.
pub fn fetch_xmltv(device_auth: &str) -> Result<String, GuideError> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut resp = agent
        .get(&xmltv_url(device_auth))
        .header("Accept-Encoding", "gzip")
        .header(
            "User-Agent",
            concat!("tvtunerlink/", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|e| GuideError::Net(e.to_string()))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(GuideError::Status(status));
    }
    let bytes = resp
        .body_mut()
        .read_to_vec()
        .map_err(|e| GuideError::Read(e.to_string()))?;
    let xml = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut dec = GzDecoder::new(bytes.as_slice());
        let mut s = String::new();
        dec.read_to_string(&mut s)
            .map_err(|e| GuideError::Read(e.to_string()))?;
        s
    } else {
        String::from_utf8(bytes).map_err(|e| GuideError::Read(e.to_string()))?
    };
    Ok(xml)
}

/// Write the cache only after a good download, so a failed fetch leaves the old file.
pub fn store_cache(path: &std::path::Path, xml: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("xml.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(xml.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

pub fn parse_xmltv(xml: &str) -> Guide {
    let mut channels = Vec::new();
    let mut programs = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        if rest.starts_with("</") {
            rest = &rest[2..];
            continue;
        }
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        let name = tag.split_whitespace().next().unwrap_or("");
        if name.starts_with('!') || name.starts_with('?') {
            continue;
        }
        let self_close = tag.ends_with('/');
        if name == "channel" && !self_close {
            let id = attr(tag, "id").unwrap_or("").to_string();
            let (inner, after) = until_close(rest, "channel");
            rest = after;
            let mut names = Vec::new();
            let mut scan = inner;
            while let Some(n) = element_text(scan, "display-name") {
                names.push(unescape(n.0));
                scan = n.1;
            }
            if !id.is_empty() {
                channels.push(GuideChannel { id, names });
            }
        } else if name == "programme" && !self_close {
            let channel_id = attr(tag, "channel").unwrap_or("").to_string();
            let start_at = attr(tag, "start").and_then(xmltv_time);
            let stop_at = attr(tag, "stop").and_then(xmltv_time);
            let (inner, after) = until_close(rest, "programme");
            rest = after;
            let title = element_text(inner, "title")
                .map(|(t, _)| unescape(t))
                .unwrap_or_default();
            if let (Some(start), Some(stop)) = (start_at, stop_at)
                && !channel_id.is_empty()
                && !title.is_empty()
                && stop > start
            {
                programs.push(Program {
                    channel_id,
                    title,
                    start,
                    stop,
                });
            }
        }
    }
    Guide { channels, programs }
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("{name}=");
    let i = tag.find(&key)?;
    let rest = &tag[i + key.len()..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &rest[1..];
    let end = rest.find(quote)?;
    Some(&rest[..end])
}

/// Body of `<name>…</name>`, and the slice after the closer. Nested same-name tags
/// aren't in the bits of XMLTV we read.
fn until_close<'a>(input: &'a str, name: &str) -> (&'a str, &'a str) {
    let end_tag = format!("</{name}>");
    match input.find(&end_tag) {
        Some(i) => (&input[..i], &input[i + end_tag.len()..]),
        None => ("", ""),
    }
}

fn element_text<'a>(input: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let open = format!("<{name}");
    let i = input.find(&open)?;
    let after = &input[i + open.len()..];
    let gt = after.find('>')?;
    if after[..gt].ends_with('/') {
        return None;
    }
    let body = &after[gt + 1..];
    let (text, rest) = until_close(body, name);
    Some((text.trim(), rest))
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// `YYYYMMDDHHMMSS` plus an optional ` +HHMM` / ` -HHMM`. Digits are local; the result is UTC.
pub fn xmltv_time(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() < 14 {
        return None;
    }
    let y: i32 = digits[0..4].parse().ok()?;
    let mo: u32 = digits[4..6].parse().ok()?;
    let d: u32 = digits[6..8].parse().ok()?;
    let h: u32 = digits[8..10].parse().ok()?;
    let mi: u32 = digits[10..12].parse().ok()?;
    let se: u32 = digits[12..14].parse().ok()?;
    let local = ymd_hms_to_unix(y, mo, d, h, mi, se)?;
    let rest = raw[digits.len()..].trim();
    let off = if rest.len() >= 5 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign: i64 = if rest.starts_with('-') { -1 } else { 1 };
        let hh: i64 = rest[1..3].parse().ok()?;
        let mm: i64 = rest[3..5].parse().ok()?;
        sign * (hh * 3600 + mm * 60)
    } else {
        0
    };
    Some(local - off)
}

fn ymd_hms_to_unix(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let mut y = i64::from(y);
    let m = i64::from(m);
    let d = i64::from(d);
    if m <= 2 {
        y -= 1;
    }
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as u64;
    let days = era * 146097 + doe as i64 - 719468;
    Some(days * 86400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s))
}

fn query_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0"?>
        <tv>
          <channel id="7.1">
            <display-name>7.1</display-name>
            <display-name>KTVU</display-name>
          </channel>
          <channel id="I9.1.abc">
            <display-name>9.1 KQED</display-name>
          </channel>
          <programme start="19700101000000 +0000" stop="19700101010000 +0000" channel="7.1">
            <title lang="en">News &amp; Weather</title>
          </programme>
          <programme start="19700101010000 +0000" stop="19700101020000 +0000" channel="7.1">
            <title>Later</title>
          </programme>
          <programme start="19700101120000 -0800" stop="19700101130000 -0800" channel="I9.1.abc">
            <title>Noon Local</title>
          </programme>
        </tv>"#;

    #[test]
    fn epoch_and_offset() {
        assert_eq!(xmltv_time("19700101000000 +0000"), Some(0));
        assert_eq!(xmltv_time("19700101000000"), Some(0));
        // 12:00 at UTC−8 is 20:00 UTC.
        assert_eq!(xmltv_time("19700101120000 -0800"), Some(20 * 3600));
        assert_eq!(xmltv_time("20000101000000 +0000"), Some(946_684_800));
        assert_eq!(xmltv_time("not a time"), None);
    }

    #[test]
    fn listings_match_the_guide_number_and_unescape() {
        let g = parse_xmltv(SAMPLE);
        assert_eq!(g.channels.len(), 2);
        let now = g.on_now("7.1", 30 * 60).unwrap();
        assert_eq!(now.title, "News & Weather");
        let next = g.upcoming("7.1", 30 * 60, 8);
        assert_eq!(next.len(), 2);
        assert_eq!(next[1].title, "Later");
        let window = g.covering("7.1", 30 * 60, 90 * 60);
        assert_eq!(window.len(), 2);
        assert_eq!(window[0].title, "News & Weather");
        assert!(g.covering("7.1", 3 * 3600, 4 * 3600).is_empty());
        // 20:00 UTC is 12:00 at UTC−8, so KQED is on.
        assert_eq!(g.on_now("9.1", 20 * 3600).unwrap().title, "Noon Local");
        assert!(g.on_now("9.1", 0).is_none());
    }

    #[test]
    fn cache_age() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(cache_is_stale(None, now));
        assert!(!cache_is_stale(Some(now - Duration::from_secs(60)), now));
        assert!(cache_is_stale(
            Some(now - MAX_AGE - Duration::from_secs(1)),
            now
        ));
    }

    #[test]
    fn https_is_not_an_unsecured_transport() {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .into();
        let err = agent
            .get("https://127.0.0.1:1/")
            .call()
            .expect_err("nothing is listening");
        let msg = err.to_string();
        assert!(
            !msg.to_lowercase().contains("unsecured"),
            "https was refused before TLS: {msg}"
        );
    }

    #[test]
    fn device_auth_is_query_encoded() {
        let url = xmltv_url("a b/c");
        assert!(url.starts_with("https://api.hdhomerun.com/api/xmltv?DeviceAuth="));
        assert!(url.contains("a%20b%2Fc"));
        assert!(!url.contains(' '));
    }
}
