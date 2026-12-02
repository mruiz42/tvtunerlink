//! A fake HDHomeRun tuner for tvtunerlink's tests and demos.
//!
//! Two listeners, like the real device: the JSON API (`discover.json`, `lineup.json`,
//! `status.json`, `lineup_status.json`, `lineup.post`) and the stream port
//! (`/auto/v<channel>`), which sends generated test clips paced in real time by their PCR.
//!
//! Channels and what they do:
//!
//! | Channel | Behaviour |
//! |---|---|
//! | 1.1 | 1080i MPEG-2 + AC-3 5.1 (3 audio tracks) |
//! | 2.1 | 480i MPEG-2 + AC-3 stereo |
//! | 3.1 | 720p H.264 + AC-3 |
//! | 4.1 | the A/V-sync clip (flash + beep every 2 s) |
//! | 5.1 | the PTS-wrap clip |
//! | 6.1 | the discontinuity / audio-layout-change clip |
//! | 8.1 | 503 `807 No Video Data` after the no-signal delay |
//! | 9.1 | sends for a few seconds, then stalls (stream lost); no codec fields |
//! | 10.1 | 503 `811` (copy-protected) |
//! | unknown | 404 |
//!
//! A stream beyond the tuner count gets 503 `805` at once; any stream during a scan gets
//! 503 `803`. A scan cuts running streams. Everything is invented: no real lineup, device
//! IDs, DeviceAuth or LAN addresses (the URLs it lists use 192.0.2.10, a documentation
//! address, so clients must rewrite them onto the host they connected to).

pub mod http;
pub mod ts_pace;

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use http::{Request, json as send_json, read_request, respond};

/// The address the fake pretends to live at, in its JSON (RFC 5737 documentation range).
pub const ADVERTISED_IP: &str = "192.0.2.10";

/// What a channel does when streamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behaviour {
    /// Stream this clip file (looping).
    Clip(&'static str),
    NoSignal,
    /// Stream the 480i clip for `stall_after`, then send nothing more.
    Stall,
    Drm,
}

#[derive(Debug, Clone)]
pub struct FakeChannel {
    pub number: &'static str,
    pub name: &'static str,
    pub video: Option<&'static str>,
    pub audio: Option<&'static str>,
    pub hd: bool,
    pub favorite: bool,
    pub behaviour: Behaviour,
}

pub const CLIP_1080I: &str = "mpeg2_1080i_ac3_51.ts";
pub const CLIP_480I: &str = "mpeg2_480i_ac3_20.ts";
pub const CLIP_H264: &str = "h264_720p_ac3.ts";
pub const CLIP_AVSYNC: &str = "avsync_720p.ts";
pub const CLIP_WRAP: &str = "wrap_480i.ts";
pub const CLIP_DISCONT: &str = "discont_layout.ts";

/// The fake lineup (9 channels).
pub fn default_lineup() -> Vec<FakeChannel> {
    let ch = |number, name, video, hd, behaviour| FakeChannel {
        number,
        name,
        video,
        audio: video.map(|_| "AC3"),
        hd,
        favorite: false,
        behaviour,
    };
    let mut l = vec![
        ch(
            "1.1",
            "FAKE-HD",
            Some("MPEG2"),
            true,
            Behaviour::Clip(CLIP_1080I),
        ),
        ch(
            "2.1",
            "FAKE-SD",
            Some("MPEG2"),
            false,
            Behaviour::Clip(CLIP_480I),
        ),
        ch(
            "3.1",
            "FAKE-264",
            Some("H264"),
            true,
            Behaviour::Clip(CLIP_H264),
        ),
        ch(
            "4.1",
            "AVSYNC",
            Some("H264"),
            true,
            Behaviour::Clip(CLIP_AVSYNC),
        ),
        ch(
            "5.1",
            "WRAP",
            Some("MPEG2"),
            false,
            Behaviour::Clip(CLIP_WRAP),
        ),
        ch(
            "6.1",
            "DISCONT",
            Some("MPEG2"),
            false,
            Behaviour::Clip(CLIP_DISCONT),
        ),
        ch("8.1", "NOSIGNAL", Some("MPEG2"), true, Behaviour::NoSignal),
        ch("9.1", "STALL", None, false, Behaviour::Stall),
        ch("10.1", "LOCKED", Some("MPEG2"), true, Behaviour::Drm),
    ];
    l[1].favorite = true;
    l
}

/// Something the fake saw, with when.
#[derive(Debug, Clone)]
pub struct Event {
    pub at: Instant,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// Any request on either port.
    Request {
        method: String,
        path: String,
        query: String,
    },
    /// A stream got a tuner (`200 OK` sent, or waiting for a no-signal answer).
    StreamOpen {
        conn: u64,
        channel: String,
        tuner: usize,
    },
    /// The client closed (or the fake cut) that stream; the tuner is free again.
    StreamClose { conn: u64 },
    /// A stream was refused with this status and `X-HDHomeRun-Error` code.
    StreamRefused {
        channel: String,
        status: u16,
        code: Option<u16>,
    },
}

/// Settings for a fake tuner.
#[derive(Debug, Clone)]
pub struct Builder {
    clips: Option<PathBuf>,
    api: SocketAddr,
    stream: SocketAddr,
    tuners: usize,
    no_signal_delay: Duration,
    stall_after: Duration,
    scan_duration: Duration,
    fail_favorites: bool,
    upgrade_available: bool,
    fail_scan: bool,
    scan_possible: bool,
}

impl Default for Builder {
    fn default() -> Self {
        let local = SocketAddr::from(([127, 0, 0, 1], 0));
        Self {
            clips: None,
            api: local,
            stream: local,
            tuners: 2,
            no_signal_delay: Duration::from_secs(10),
            stall_after: Duration::from_secs(3),
            scan_duration: Duration::from_secs(10),
            fail_favorites: false,
            upgrade_available: false,
            fail_scan: false,
            scan_possible: true,
        }
    }
}

impl Builder {
    /// Directory with the generated clips (`ci/make-test-clips.sh`). Without it (or with a
    /// clip missing) streams send TS null packets.
    pub fn clips(mut self, dir: impl Into<PathBuf>) -> Self {
        self.clips = Some(dir.into());
        self
    }
    pub fn api_addr(mut self, a: SocketAddr) -> Self {
        self.api = a;
        self
    }
    pub fn stream_addr(mut self, a: SocketAddr) -> Self {
        self.stream = a;
        self
    }
    pub fn tuners(mut self, n: usize) -> Self {
        self.tuners = n;
        self
    }
    pub fn no_signal_delay(mut self, d: Duration) -> Self {
        self.no_signal_delay = d;
        self
    }
    pub fn stall_after(mut self, d: Duration) -> Self {
        self.stall_after = d;
        self
    }
    pub fn scan_duration(mut self, d: Duration) -> Self {
        self.scan_duration = d;
        self
    }
    pub fn fail_favorites(mut self, on: bool) -> Self {
        self.fail_favorites = on;
        self
    }
    /// Answer 503 to `scan=start` (as a device that refuses, e.g. while recording).
    pub fn fail_scan(mut self, on: bool) -> Self {
        self.fail_scan = on;
        self
    }
    /// Report `ScanPossible: 0`, and refuse `scan=start`.
    pub fn scan_possible(mut self, on: bool) -> Self {
        self.scan_possible = on;
        self
    }
    pub fn upgrade_available(mut self, on: bool) -> Self {
        self.upgrade_available = on;
        self
    }

    /// Bind both ports and start serving in background threads.
    pub fn start(self) -> io::Result<Handle> {
        let api = TcpListener::bind(self.api)?;
        let stream = TcpListener::bind(self.stream)?;
        let (api_addr, stream_addr) = (api.local_addr()?, stream.local_addr()?);
        let state = Arc::new(State {
            cfg: self.clone(),
            stream_port: stream_addr.port(),
            inner: Mutex::new(Inner {
                lineup: default_lineup(),
                tuners: vec![None; self.tuners],
                scan: None,
                events: Vec::new(),
                fail_favorites: self.fail_favorites,
            }),
            clips: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            stop: AtomicBool::new(false),
        });
        for (listener, is_api) in [(api, true), (stream, false)] {
            listener.set_nonblocking(true)?;
            let st = state.clone();
            thread::Builder::new()
                .name(if is_api { "fake-api" } else { "fake-stream" }.into())
                .spawn(move || accept_loop(listener, st, is_api))?;
        }
        Ok(Handle {
            api: api_addr,
            stream: stream_addr,
            state,
        })
    }
}

/// Entry point: `FakeTuner::builder()…start()`.
pub struct FakeTuner;

impl FakeTuner {
    pub fn builder() -> Builder {
        Builder::default()
    }
}

/// A running fake. Dropping it stops the listeners and cuts open streams.
pub struct Handle {
    pub api: SocketAddr,
    pub stream: SocketAddr,
    state: Arc<State>,
}

impl Handle {
    /// `127.0.0.1:<api port>`, what a user would type.
    pub fn api_host(&self) -> String {
        self.api.to_string()
    }

    /// Everything seen so far.
    pub fn events(&self) -> Vec<Event> {
        self.state.lock().events.clone()
    }

    /// Streams currently holding a tuner.
    pub fn active_streams(&self) -> usize {
        self.state.lock().tuners.iter().flatten().count()
    }

    /// The favorite flag of a channel, as the fake now has it.
    pub fn is_favorite(&self, number: &str) -> Option<bool> {
        self.state
            .lock()
            .lineup
            .iter()
            .find(|c| c.number == number)
            .map(|c| c.favorite)
    }

    pub fn set_fail_favorites(&self, on: bool) {
        self.state.lock().fail_favorites = on;
    }

    /// Start a scan as if someone pressed Scan on the device.
    pub fn start_scan(&self) {
        self.state.start_scan();
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::SeqCst);
        let mut inner = self.state.lock();
        for t in inner.tuners.iter_mut() {
            if let Some(u) = t.take() {
                let _ = u.sock.shutdown(Shutdown::Both);
            }
        }
    }
}

struct TunerUse {
    conn: u64,
    channel: String,
    name: String,
    sock: TcpStream,
}

impl Clone for TunerUse {
    fn clone(&self) -> Self {
        Self {
            conn: self.conn,
            channel: self.channel.clone(),
            name: self.name.clone(),
            sock: self.sock.try_clone().expect("clone socket"),
        }
    }
}

struct Scan {
    started: Instant,
}

struct Inner {
    lineup: Vec<FakeChannel>,
    tuners: Vec<Option<TunerUse>>,
    scan: Option<Scan>,
    events: Vec<Event>,
    fail_favorites: bool,
}

struct State {
    cfg: Builder,
    stream_port: u16,
    inner: Mutex<Inner>,
    clips: Mutex<HashMap<&'static str, Arc<Vec<u8>>>>,
    next_conn: AtomicU64,
    stop: AtomicBool,
}

impl State {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log(&self, kind: EventKind) {
        self.lock().events.push(Event {
            at: Instant::now(),
            kind,
        });
    }

    /// Finish a scan whose time is up: the lineup changes (one channel added, one gone).
    fn tick_scan(&self) {
        let mut inner = self.lock();
        if inner
            .scan
            .as_ref()
            .is_some_and(|s| s.started.elapsed() >= self.cfg.scan_duration)
        {
            inner.scan = None;
            inner.lineup.retain(|c| c.number != "6.1");
            inner.lineup.push(FakeChannel {
                number: "11.1",
                name: "NEWCHAN",
                video: Some("MPEG2"),
                audio: Some("AC3"),
                hd: false,
                favorite: false,
                behaviour: Behaviour::Clip(CLIP_480I),
            });
        }
    }

    fn start_scan(&self) {
        let mut inner = self.lock();
        inner.scan = Some(Scan {
            started: Instant::now(),
        });
        // A scan takes every tuner: running streams are cut.
        for t in inner.tuners.iter_mut() {
            if let Some(u) = t.take() {
                let _ = u.sock.shutdown(Shutdown::Both);
            }
        }
    }

    fn clip(&self, name: &'static str) -> Option<Arc<Vec<u8>>> {
        let dir = self.cfg.clips.as_ref()?;
        let mut cache = self.clips.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = cache.get(name) {
            return Some(c.clone());
        }
        let data = Arc::new(std::fs::read(dir.join(name)).ok()?);
        cache.insert(name, data.clone());
        Some(data)
    }
}

fn accept_loop(listener: TcpListener, state: Arc<State>, is_api: bool) {
    while !state.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((sock, _)) => {
                let _ = sock.set_nonblocking(false);
                let st = state.clone();
                let _ = thread::Builder::new()
                    .name("fake-conn".into())
                    .spawn(move || {
                        let r = if is_api {
                            serve_api(sock, &st)
                        } else {
                            serve_stream(sock, &st)
                        };
                        if let Err(e) = r {
                            // Clients closing mid-stream is normal; anything else is worth a line.
                            if !matches!(
                                e.kind(),
                                io::ErrorKind::BrokenPipe
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::NotConnected
                            ) {
                                eprintln!("fake-tuner: {e}");
                            }
                        }
                    });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                eprintln!("fake-tuner: accept: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn log_request(st: &State, r: &Request) {
    st.log(EventKind::Request {
        method: r.method.clone(),
        path: r.path.clone(),
        query: r.query.clone(),
    });
}

fn stream_url(st: &State, number: &str) -> String {
    format!("http://{ADVERTISED_IP}:{}/auto/v{number}", st.stream_port)
}

fn lineup_json(st: &State) -> Value {
    let inner = st.lock();
    Value::Array(
        inner
            .lineup
            .iter()
            .map(|c| {
                let mut o = json!({
                    "GuideNumber": c.number,
                    "GuideName": c.name,
                    "URL": stream_url(st, c.number),
                });
                let m = o.as_object_mut().expect("object");
                // Like the real device: optional fields only when known / true.
                if let Some(v) = c.video {
                    m.insert("VideoCodec".into(), v.into());
                    m.insert("SignalStrength".into(), 88.into());
                    m.insert("SignalQuality".into(), 91.into());
                }
                if let Some(a) = c.audio {
                    m.insert("AudioCodec".into(), a.into());
                }
                if c.hd {
                    m.insert("HD".into(), 1.into());
                }
                if c.favorite {
                    m.insert("Favorite".into(), 1.into());
                }
                if c.behaviour == Behaviour::Drm {
                    m.insert("DRM".into(), 1.into());
                }
                o
            })
            .collect(),
    )
}

fn serve_api(mut sock: TcpStream, st: &State) -> io::Result<()> {
    let r = read_request(&mut sock)?;
    log_request(st, &r);
    st.tick_scan();
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/discover.json") => {
            let mut d = json!({
                "FriendlyName": "Fake Tuner",
                "ModelNumber": "HDFX-2US",
                "FirmwareName": "hdhomerun_dvr_atsc",
                "FirmwareVersion": "20990101",
                "DeviceID": "1234ABCD",
                "DeviceAuth": "placeholder",
                "BaseURL": format!("http://{ADVERTISED_IP}"),
                "LineupURL": format!("http://{ADVERTISED_IP}/lineup.json"),
                "TunerCount": st.cfg.tuners,
            });
            if st.cfg.upgrade_available {
                d["UpgradeAvailable"] = "20991231".into();
            }
            send_json(&mut sock, &d)
        }
        ("GET", "/lineup.json") => send_json(&mut sock, &lineup_json(st)),
        ("GET", "/lineup_status.json") => {
            let v = match &st.lock().scan {
                Some(s) => {
                    let p = (s.started.elapsed().as_secs_f64()
                        / st.cfg.scan_duration.as_secs_f64().max(0.001)
                        * 100.0)
                        .min(99.0) as u32;
                    json!({"ScanInProgress": 1, "Progress": p, "Found": p * 9 / 100})
                }
                None => json!({
                    "ScanInProgress": 0, "ScanPossible": u8::from(st.cfg.scan_possible),
                    "Source": "Antenna", "SourceList": ["Antenna", "Cable"],
                }),
            };
            send_json(&mut sock, &v)
        }
        ("GET", "/status.json") => {
            let inner = st.lock();
            let v: Vec<Value> = inner
                .tuners
                .iter()
                .enumerate()
                .map(|(i, t)| match t {
                    None => json!({"Resource": format!("tuner{i}")}),
                    Some(u) => json!({
                        "Resource": format!("tuner{i}"),
                        "VctNumber": u.channel, "VctName": u.name,
                        "Frequency": 177_000_000 + i as u64 * 6_000_000,
                        "SignalStrengthPercent": 88, "SignalQualityPercent": 91,
                        "SymbolQualityPercent": 100, "NetworkRate": 8_800_000,
                        "TargetIP": "192.0.2.20",
                    }),
                })
                .collect();
            drop(inner);
            send_json(&mut sock, &Value::Array(v))
        }
        ("POST", "/lineup.post") => lineup_post(&mut sock, st, &r),
        _ => respond(&mut sock, 404, "Not Found", &[], b""),
    }
}

fn lineup_post(sock: &mut TcpStream, st: &State, r: &Request) -> io::Result<()> {
    if let Some(fav) = r.param("favorite") {
        if st.lock().fail_favorites {
            return respond(sock, 500, "Internal Server Error", &[], b"");
        }
        // `+7.1` / `%2B7.1` set, `-7.1` clear. A `+` decoded as a space by some client
        // libraries is accepted too.
        let (on, number) = match fav.chars().next() {
            Some('+' | ' ') => (true, &fav[1..]),
            Some('-') => (false, &fav[1..]),
            _ => return respond(sock, 400, "Bad Request", &[], b""),
        };
        let mut inner = st.lock();
        return match inner.lineup.iter_mut().find(|c| c.number == number) {
            Some(c) => {
                c.favorite = on;
                drop(inner);
                respond(sock, 200, "OK", &[], b"")
            }
            None => {
                drop(inner);
                respond(sock, 400, "Bad Request", &[], b"")
            }
        };
    }
    match r.param("scan").as_deref() {
        Some("start") => {
            // Like the device's web page: `source` is one of SourceList, sent raw.
            let source_ok = matches!(r.param("source").as_deref(), Some("Antenna" | "Cable"));
            if !source_ok || !st.cfg.scan_possible {
                return respond(sock, 400, "Bad Request", &[], b"");
            }
            if st.cfg.fail_scan {
                return respond(sock, 503, "Service Unavailable", &[], b"");
            }
            st.start_scan();
            respond(sock, 200, "OK", &[], b"")
        }
        Some("abort") => {
            st.lock().scan = None;
            respond(sock, 200, "OK", &[], b"")
        }
        _ => respond(sock, 400, "Bad Request", &[], b""),
    }
}

fn refuse(
    sock: &mut TcpStream,
    st: &State,
    channel: &str,
    status: u16,
    code: Option<(u16, &str)>,
) -> io::Result<()> {
    st.log(EventKind::StreamRefused {
        channel: channel.to_string(),
        status,
        code: code.map(|c| c.0),
    });
    let reason = if status == 404 {
        "Not Found"
    } else {
        "Service Unavailable"
    };
    let headers: Vec<(&str, String)> = code
        .map(|(c, t)| vec![("X-HDHomeRun-Error", format!("{c} {t}"))])
        .unwrap_or_default();
    respond(sock, status, reason, &headers, b"")
}

/// Free the tuner and log the close, once: whoever notices first (the watcher seeing
/// the client's FIN, or the server ending the stream itself).
fn release(st: &State, conn: u64, tuner: usize, done: &AtomicBool) {
    if done.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut inner = st.lock();
    let mine = inner.tuners[tuner].as_ref().is_some_and(|u| u.conn == conn);
    if mine {
        inner.tuners[tuner] = None;
    }
    inner.events.push(Event {
        at: Instant::now(),
        kind: EventKind::StreamClose { conn },
    });
}

struct Release<'a> {
    st: &'a State,
    conn: u64,
    tuner: usize,
    done: Arc<AtomicBool>,
}

impl Drop for Release<'_> {
    fn drop(&mut self) {
        release(self.st, self.conn, self.tuner, &self.done);
    }
}

fn serve_stream(mut sock: TcpStream, st: &Arc<State>) -> io::Result<()> {
    let r = read_request(&mut sock)?;
    log_request(st, &r);
    st.tick_scan();
    let Some(number) = r.path.strip_prefix("/auto/v").map(str::to_string) else {
        return refuse(&mut sock, st, &r.path, 404, None);
    };
    let duration = r
        .param("duration")
        .and_then(|d| d.parse::<u64>().ok())
        .map(Duration::from_secs);
    if st.lock().scan.is_some() {
        return refuse(&mut sock, st, &number, 503, Some((803, "System Busy")));
    }
    let Some(chan) = st
        .lock()
        .lineup
        .iter()
        .find(|c| c.number == number)
        .cloned()
    else {
        return refuse(&mut sock, st, &number, 404, None);
    };
    if chan.behaviour == Behaviour::Drm {
        return refuse(
            &mut sock,
            st,
            &number,
            503,
            Some((811, "Content Protection Required")),
        );
    }
    let conn = st.next_conn.fetch_add(1, Ordering::SeqCst);
    let tuner = {
        let mut inner = st.lock();
        match inner.tuners.iter().position(Option::is_none) {
            Some(i) => {
                inner.tuners[i] = Some(TunerUse {
                    conn,
                    channel: chan.number.to_string(),
                    name: chan.name.to_string(),
                    sock: sock.try_clone()?,
                });
                inner.events.push(Event {
                    at: Instant::now(),
                    kind: EventKind::StreamOpen {
                        conn,
                        channel: number.clone(),
                        tuner: i,
                    },
                });
                Some(i)
            }
            None => None,
        }
    };
    let Some(tuner) = tuner else {
        return refuse(
            &mut sock,
            st,
            &number,
            503,
            Some((805, "All Tuners In Use")),
        );
    };
    let released = Arc::new(AtomicBool::new(false));
    let _release = Release {
        st,
        conn,
        tuner,
        done: released.clone(),
    };

    // Notice the client closing (or a scan cutting us) right away: a read returns 0.
    // The watcher frees the tuner and logs the close itself, at the moment of the FIN.
    let closed = Arc::new(AtomicBool::new(false));
    {
        let mut watch = sock.try_clone()?;
        let closed = closed.clone();
        let (st2, released) = (st.clone(), released.clone());
        thread::Builder::new()
            .name("fake-watch".into())
            .spawn(move || {
                let mut b = [0u8; 256];
                let _ = watch.set_read_timeout(None);
                while let Ok(n) = watch.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                }
                closed.store(true, Ordering::SeqCst);
                release(&st2, conn, tuner, &released);
            })?;
    }
    let gone = || closed.load(Ordering::SeqCst) || st.stop.load(Ordering::SeqCst);

    if chan.behaviour == Behaviour::NoSignal {
        let until = Instant::now() + st.cfg.no_signal_delay;
        while Instant::now() < until {
            if gone() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        return refuse(&mut sock, st, &number, 503, Some((807, "No Video Data")));
    }

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: video/mpeg\r\nX-HDHomeRun-Resource: tuner{tuner}\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(head.as_bytes())?;
    let clip_name = match chan.behaviour {
        Behaviour::Clip(c) => c,
        _ => CLIP_480I,
    };
    let stall_at = (chan.behaviour == Behaviour::Stall).then_some(st.cfg.stall_after);
    let clip = st.clip(clip_name);
    let start = Instant::now();
    let end = duration.map(|d| start + d);
    let null_ts: Vec<u8> = {
        let mut p = [0xFFu8; ts_pace::PACKET];
        p[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        p.repeat(7)
    };
    let mut pacer = clip.as_deref().map(|c| ts_pace::Pacer::new(c));
    let mut fallback_t = Duration::ZERO;
    loop {
        if gone() || end.is_some_and(|e| Instant::now() >= e) {
            break;
        }
        let (at, chunk): (Duration, &[u8]) = match pacer.as_mut().and_then(|p| p.next_chunk()) {
            Some(x) => x,
            None => {
                // No clip: null packets at about 1 Mb/s.
                fallback_t += Duration::from_millis(10);
                (fallback_t, &null_ts)
            }
        };
        if stall_at.is_some_and(|s| at >= s) {
            // Stop sending, keep the connection (and the tuner) until the client gives up.
            while !gone() {
                thread::sleep(Duration::from_millis(10));
            }
            break;
        }
        let due = start + at;
        while Instant::now() < due {
            if gone() {
                return Ok(());
            }
            thread::sleep((due - Instant::now()).min(Duration::from_millis(20)));
        }
        if sock.write_all(chunk).is_err() {
            break;
        }
    }
    let _ = sock.shutdown(Shutdown::Both);
    Ok(())
}
