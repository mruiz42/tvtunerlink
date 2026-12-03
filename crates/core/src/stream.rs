//! The live MPEG-TS stream: a minimal HTTP/1.1 client on a raw `TcpStream`.
//!
//! Why not ureq: on a channel change the old connection must close *at once*, because
//! the tuner stays allocated until the client closes TCP. A [`CancelToken`] shuts the
//! socket down from another thread, even while waiting for the response headers (a
//! no-signal answer takes about 10 s). Idle reads on the endless body also need a stall
//! timeout. And the `X-HDHomeRun-Error` code tells "both tuners busy" from "no signal",
//! which a generic 503 doesn't.
//!
//! The tuner answers with `Connection: close` and no chunking, so after the headers the
//! rest of the socket is the TS body.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::addr::parse_http_url;

/// Timeouts for opening and reading a stream.
#[derive(Debug, Clone, Copy)]
pub struct StreamOpts {
    pub connect_timeout: Duration,
    /// Until the response headers. A no-signal 503 arrives after about 10 s.
    pub header_timeout: Duration,
    /// Longest gap in the body before the stream counts as lost.
    pub stall_timeout: Duration,
}

impl Default for StreamOpts {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            header_timeout: Duration::from_secs(15),
            stall_timeout: Duration::from_secs(5),
        }
    }
}

/// Why a stream couldn't start or stopped. `Display` is short UI text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TuneError {
    #[error("All tuners are in use")]
    AllTunersBusy,
    #[error("That tuner is in use")]
    TunerInUse,
    #[error("No signal")]
    NoSignal,
    #[error("The tuner is busy scanning for channels")]
    DeviceBusy,
    #[error("This channel is no longer in the lineup")]
    UnknownChannel,
    #[error("This channel is copy-protected and can't be played")]
    ContentProtected,
    #[error("Tuner error {}: {text}", code.map(|c| c.to_string()).unwrap_or_else(|| status.to_string()))]
    Unavailable {
        status: u16,
        code: Option<u16>,
        text: String,
    },
    #[error("Can't reach the tuner ({0})")]
    Unreachable(String),
    #[error("The tuner didn't answer")]
    NoResponse,
    #[error("Unexpected answer from the tuner: {0}")]
    BadResponse(String),
    #[error("Stopped")]
    Cancelled,
    #[error("The stream was lost")]
    StreamLost,
}

impl TuneError {
    /// Map a non-200 answer: the HTTP status and the `X-HDHomeRun-Error` header
    /// (e.g. `805 All Tuners In Use`).
    pub fn from_response(status: u16, hdhr_error: Option<&str>) -> TuneError {
        let (code, text) = match hdhr_error.map(str::trim) {
            Some(h) => {
                let (num, rest) = h.split_once(' ').unwrap_or((h, ""));
                (num.parse::<u16>().ok(), rest.trim().to_string())
            }
            None => (None, String::new()),
        };
        match (status, code) {
            (_, Some(805)) => TuneError::AllTunersBusy,
            (_, Some(804)) => TuneError::TunerInUse,
            (_, Some(806 | 807)) => TuneError::NoSignal,
            (_, Some(803)) => TuneError::DeviceBusy,
            (_, Some(801)) | (404, None) => TuneError::UnknownChannel,
            (_, Some(811)) => TuneError::ContentProtected,
            _ => TuneError::Unavailable { status, code, text },
        }
    }

    /// A stable machine-readable name (logs, screenshot JSON, tests).
    pub fn kind(&self) -> &'static str {
        match self {
            TuneError::AllTunersBusy => "all_tuners_busy",
            TuneError::TunerInUse => "tuner_in_use",
            TuneError::NoSignal => "no_signal",
            TuneError::DeviceBusy => "device_busy",
            TuneError::UnknownChannel => "unknown_channel",
            TuneError::ContentProtected => "content_protected",
            TuneError::Unavailable { .. } => "unavailable",
            TuneError::Unreachable(_) => "unreachable",
            TuneError::NoResponse => "no_response",
            TuneError::BadResponse(_) => "bad_response",
            TuneError::Cancelled => "cancelled",
            TuneError::StreamLost => "stream_lost",
        }
    }
}

#[derive(Default)]
struct CancelInner {
    cancelled: AtomicBool,
    sock: Mutex<Option<TcpStream>>,
}

/// Stops a stream from another thread: sets a flag and shuts the socket down, so the
/// tuner is freed right away and any blocked read returns.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<CancelInner>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        if let Some(s) = self.0.sock.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// Remember the socket so `cancel` can shut it; shut it now if already cancelled.
    fn register(&self, s: &TcpStream) {
        if let Ok(clone) = s.try_clone() {
            *self.0.sock.lock().unwrap_or_else(|e| e.into_inner()) = Some(clone);
        }
        if self.is_cancelled() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// An open stream: `Read` yields the MPEG-TS body.
///
/// Reads fail with `ErrorKind::TimedOut` after [`StreamOpts::stall_timeout`] without
/// data, and return `Ok(0)` at the end of the stream or once cancelled.
pub struct TunerStream {
    sock: TcpStream,
    /// Body bytes that arrived together with the headers.
    pending: Vec<u8>,
    pos: usize,
    resource: Option<String>,
    cancel: CancelToken,
}

const MAX_HEADER: usize = 16 * 1024;

impl TunerStream {
    /// Request `url` (an `http://…/auto/v7.1` stream URL) and wait for the answer.
    ///
    /// Errors: the tuner's refusal mapped by [`TuneError::from_response`], or
    /// `Unreachable`, `NoResponse` (headers took longer than `header_timeout`),
    /// `BadResponse`, `Cancelled`.
    pub fn open(url: &str, opts: &StreamOpts, cancel: &CancelToken) -> Result<Self, TuneError> {
        let target = parse_http_url(url).map_err(|e| TuneError::BadResponse(e.to_string()))?;
        if cancel.is_cancelled() {
            return Err(TuneError::Cancelled);
        }
        let addrs: Vec<_> = (target.connect_host.as_str(), target.port)
            .to_socket_addrs()
            .map_err(|e| TuneError::Unreachable(e.to_string()))?
            .collect();
        let mut last = String::from("no address");
        let mut sock = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, opts.connect_timeout) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last = e.to_string(),
            }
        }
        let mut sock = sock.ok_or(TuneError::Unreachable(last))?;
        cancel.register(&sock);
        let _ = sock.set_nodelay(true);
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: tvtunerlink/{}\r\nConnection: close\r\n\r\n",
            target.path,
            target.host_header,
            env!("CARGO_PKG_VERSION")
        );
        sock.write_all(req.as_bytes())
            .map_err(|e| cancelled_or(cancel, TuneError::Unreachable(e.to_string())))?;

        let (head, body) = read_head(&mut sock, opts.header_timeout, cancel)?;
        let resp = parse_head(&head)?;
        if resp.status != 200 {
            return Err(TuneError::from_response(
                resp.status,
                resp.header("x-hdhomerun-error"),
            ));
        }
        if resp
            .header("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
        {
            return Err(TuneError::BadResponse(
                "chunked streams aren't supported".into(),
            ));
        }
        sock.set_read_timeout(Some(opts.stall_timeout))
            .map_err(|e| TuneError::Unreachable(e.to_string()))?;
        Ok(Self {
            sock,
            pending: body,
            pos: 0,
            resource: resp.header("x-hdhomerun-resource").map(str::to_string),
            cancel: cancel.clone(),
        })
    }

    /// Which tuner serves this stream (`tuner0`), from `X-HDHomeRun-Resource`.
    pub fn resource(&self) -> Option<&str> {
        self.resource.as_deref()
    }
}

fn cancelled_or(cancel: &CancelToken, e: TuneError) -> TuneError {
    if cancel.is_cancelled() {
        TuneError::Cancelled
    } else {
        e
    }
}

/// Read until the blank line ending the headers. Returns (headers, body bytes after).
fn read_head(
    sock: &mut TcpStream,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<(Vec<u8>, Vec<u8>), TuneError> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find_blank_line(&buf) {
            let body = buf.split_off(end + 4);
            return Ok((buf, body));
        }
        if buf.len() > MAX_HEADER {
            return Err(TuneError::BadResponse("headers too long".into()));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(TuneError::NoResponse);
        }
        // Wake at least every 250 ms to notice a cancel even if the shutdown raced.
        let _ = sock.set_read_timeout(Some(left.min(Duration::from_millis(250))));
        match sock.read(&mut chunk) {
            Ok(0) => {
                return Err(cancelled_or(
                    cancel,
                    TuneError::BadResponse("connection closed before an answer".into()),
                ));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if cancel.is_cancelled() {
                    return Err(TuneError::Cancelled);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(cancelled_or(cancel, TuneError::Unreachable(e.to_string()))),
        }
    }
}

fn find_blank_line(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn parse_head(head: &[u8]) -> Result<Head, TuneError> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let (proto, code) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if !proto.starts_with("HTTP/1.") {
        return Err(TuneError::BadResponse(format!(
            "not HTTP: {}",
            status_line.chars().take(40).collect::<String>()
        )));
    }
    let status = code
        .parse::<u16>()
        .map_err(|_| TuneError::BadResponse(format!("bad status line {status_line:?}")))?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok(Head { status, headers })
}

impl Read for TunerStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.pending.len() {
            let n = buf.len().min(self.pending.len() - self.pos);
            buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            if self.pos == self.pending.len() {
                self.pending = Vec::new();
                self.pos = 0;
            }
            return Ok(n);
        }
        if self.cancel.is_cancelled() {
            return Ok(0);
        }
        loop {
            match self.sock.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "no data from the tuner",
                    ));
                }
                // A cancel shuts the socket; report that as a normal end.
                Err(_) if self.cancel.is_cancelled() => return Ok(0),
                other => return other,
            }
        }
    }
}

impl Drop for TunerStream {
    fn drop(&mut self) {
        // Close now rather than whenever the fd goes: the tuner stays busy until then.
        let _ = self.sock.shutdown(Shutdown::Both);
    }
}

/// The same stream URL, closed by the tuner after `seconds` (a recording that should
/// not run forever if the app forgets to hang up).
pub fn with_duration(url: &str, seconds: u64) -> String {
    let seconds = seconds.max(1);
    if url.contains('?') {
        format!("{url}&duration={seconds}")
    } else {
        format!("{url}?duration={seconds}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_tuner_errors() {
        use TuneError::*;
        let m = TuneError::from_response;
        assert_eq!(m(503, Some("805 All Tuners In Use")), AllTunersBusy);
        assert_eq!(m(503, Some("804 Tuner In Use")), TunerInUse);
        assert_eq!(m(503, Some("807 No Video Data")), NoSignal);
        assert_eq!(m(503, Some("806 Tune Failed")), NoSignal);
        assert_eq!(m(503, Some("803 System Busy")), DeviceBusy);
        assert_eq!(m(404, None), UnknownChannel);
        assert_eq!(m(404, Some("801 Unknown Channel")), UnknownChannel);
        assert_eq!(
            m(503, Some("811 Content Protection Required")),
            ContentProtected
        );
        assert_eq!(
            m(503, None),
            Unavailable {
                status: 503,
                code: None,
                text: String::new()
            }
        );
        let other = m(503, Some("809 Something New"));
        assert_eq!(other.kind(), "unavailable");
        assert_eq!(other.to_string(), "Tuner error 809: Something New");
    }

    #[test]
    fn duration_query_joins_an_existing_query() {
        assert_eq!(
            with_duration("http://192.0.2.10:5004/auto/v7.1", 90),
            "http://192.0.2.10:5004/auto/v7.1?duration=90"
        );
        assert_eq!(
            with_duration("http://192.0.2.10:5004/auto/v7.1?transcode=none", 0),
            "http://192.0.2.10:5004/auto/v7.1?transcode=none&duration=1"
        );
    }

    #[test]
    fn parses_heads() {
        let h = parse_head(
            b"HTTP/1.1 200 OK\r\nContent-Type: video/mpeg\r\nX-HDHomeRun-Resource: tuner1\r\n",
        )
        .unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.header("x-hdhomerun-resource"), Some("tuner1"));
        assert!(parse_head(b"SSH-2.0-x\r\n").is_err());
        assert_eq!(find_blank_line(b"a\r\n\r\nbody"), Some(1));
    }
}
