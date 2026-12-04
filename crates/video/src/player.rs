//! One playing channel: MPEG-TS bytes in, frames to a channel and PCM to [`AudioOut`].
//!
//! Three threads:
//! - **net**: reads the source (the tuner's HTTP body) in 64 KB chunks into a bounded
//!   queue. Reading never waits for the decoders, and a stall (the source's read timeout)
//!   or the end is reported as an event.
//! - **demux**: libavformat over that queue; decodes audio right here (AC-3 runs at about
//!   1000× real time) into [`AudioOut`], and passes video packets on (bounded, ~10 s).
//! - **video**: decode, deinterlace, NV12; frames go to a small bounded channel that the
//!   GUI drains into its [`crate::sync::Presenter`]. When the GUI doesn't drain it (a
//!   hidden window), frames are dropped, never waited on: sound and the stream go on.
//!
//! Stopping sets a flag every thread checks; the caller closes the source first (the
//! socket shutdown frees the tuner at once), so the joins are quick and happen in the
//! background.

use std::collections::VecDeque;
use std::io::{self, Read, Seek};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError, channel, sync_channel,
};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::demux::{Demuxer, PacketKind, Track};
use crate::sync::AudioOut;
use crate::{AudioDecoder, Codec, Frame, HwMode, VideoPipeline, ff};

/// Settings for one playback.
#[derive(Debug, Clone)]
pub struct PlayerOpts {
    pub hw: HwMode,
    pub deinterlace: bool,
    /// Preferred audio language (ISO 639, e.g. `spa`), from the user's last choice.
    pub language: Option<String>,
    /// Start on this track index instead (command line / tests).
    pub track: Option<usize>,
}

impl Default for PlayerOpts {
    fn default() -> Self {
        Self {
            hw: HwMode::Auto,
            deinterlace: true,
            language: None,
            track: None,
        }
    }
}

/// Why playback stopped by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The source ended (the tuner closed the stream).
    Ended,
    /// No data for the source's stall timeout, or a read error.
    Lost(String),
    /// The stream couldn't be opened or decoded.
    Failed(String),
}

/// What the player tells its owner.
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    /// The stream opened: codec, audio tracks and the one playing.
    Opened {
        codec: Codec,
        tracks: Vec<Track>,
        track: Option<usize>,
    },
    /// The video decoder is set up: the hardware backend, or `None` for software.
    Decoder {
        hw: Option<&'static str>,
    },
    /// The first picture was decoded.
    FirstFrame {
        at: Instant,
    },
    /// Audio is decoding (or `None`: no track / no decoder; video plays without sound).
    Audio(Option<String>),
    /// The audio track list or the chosen track changed.
    Tracks {
        tracks: Vec<Track>,
        track: Option<usize>,
    },
    Stopped(StopReason),
}

/// The bounded queue between the net thread and the demuxer.
enum Chunk {
    Data(Vec<u8>),
    Error(String),
}

/// `Read` over the net thread's queue: blocks (with a cancel check every 250 ms) and
/// returns `Ok(0)` at the end or once cancelled. Never `WouldBlock` (that would poison
/// FFmpeg's custom I/O).
struct QueueReader {
    rx: Receiver<Chunk>,
    cur: Vec<u8>,
    pos: usize,
    cancel: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

impl Read for QueueReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.cur.len() {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(0);
            }
            match self.rx.recv_timeout(Duration::from_millis(250)) {
                Ok(Chunk::Data(d)) => {
                    self.cur = d;
                    self.pos = 0;
                }
                Ok(Chunk::Error(e)) => {
                    *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                    return Ok(0);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            }
        }
        let n = buf.len().min(self.cur.len() - self.pos);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// A readable, seekable byte source. One trait so it can be a trait object
/// (`dyn Read + Seek` is not allowed: both are non-auto traits).
pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// Passed to the opener of a disk-backed stream so the reader can be interrupted
/// for a seek once the demuxer has finished probing.
pub struct ShiftIo {
    pub cancel: Arc<AtomicBool>,
    /// Raised while a seek is waiting to be applied.
    pub wake: Arc<AtomicBool>,
    /// Set by the demuxer after the stream is open. Before that, `wake` is ignored.
    pub armed: Arc<AtomicBool>,
}

struct SeekCtrl {
    pos: Mutex<Option<u64>>,
    wake: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    video: Arc<VidQ>,
}

/// Video packets the demuxer can drop on a seek. The live path does not use this.
struct VidQ {
    inner: Mutex<VecDeque<VidItem>>,
    cv: Condvar,
    closed: AtomicBool,
}

struct VidItem {
    epoch: u64,
    pts_us: Option<i64>,
    pkt: ff::Packet,
}

/// About 1.5 s of pictures, and a hard cap so a stream with no PTS cannot grow forever.
const PACE_PACKETS: usize = 180;
const PACE_SPAN_US: i64 = 1_500_000;

impl VidQ {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<VidItem>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn covers(q: &VecDeque<VidItem>) -> bool {
        if q.len() >= PACE_PACKETS {
            return true;
        }
        let Some(first) = q.iter().find_map(|i| i.pts_us) else {
            return q.len() >= 48;
        };
        let Some(last) = q.iter().rev().find_map(|i| i.pts_us) else {
            return q.len() >= 48;
        };
        last.saturating_sub(first) >= PACE_SPAN_US
    }

    /// Block while the queue already holds [`PACE_AUDIO`] of pictures. False if cancelled.
    fn push(&self, item: VidItem, cancel: &AtomicBool, wake: &AtomicBool) -> bool {
        let mut g = self.lock();
        loop {
            if self.closed.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                return false;
            }
            if wake.load(Ordering::SeqCst) {
                return false;
            }
            if !Self::covers(&g) {
                g.push_back(item);
                self.cv.notify_all();
                return true;
            }
            let (ng, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(30))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }

    fn pop(&self, cancel: &AtomicBool) -> Option<VidItem> {
        let mut g = self.lock();
        loop {
            if let Some(item) = g.pop_front() {
                self.cv.notify_all();
                return Some(item);
            }
            if self.closed.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                return None;
            }
            let (ng, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(250))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    }

    fn clear(&self) {
        self.lock().clear();
        self.cv.notify_all();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }
}

/// A running playback. Dropping it stops it (threads are joined in the background).
pub struct Player {
    /// Frames dropped because nobody was taking them (hidden window).
    discarded: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    track_req: Arc<AtomicUsize>,
    threads: Vec<JoinHandle<()>>,
    /// Decoded frames, in presentation order. Drain into a `Presenter`.
    pub frames: Receiver<Frame>,
    /// Events, see [`PlayerEvent`].
    pub events: Receiver<PlayerEvent>,
    /// Set for disk-backed playback, which can seek without rebuilding the decoder.
    seek: Option<Arc<SeekCtrl>>,
}

const NO_REQUEST: usize = usize::MAX;
/// Net → demux: 64 × 64 KB ≈ 4 MB, about 4 s of 1080i.
const NET_QUEUE: usize = 64;
/// Demux → video: about 10 s of pictures.
const VIDEO_QUEUE: usize = 600;
/// Video → GUI.
const FRAME_QUEUE: usize = 8;

impl Player {
    /// Start playing `source` (e.g. a `TunerStream`). PCM goes to `audio`, which is
    /// reset first (a new channel).
    pub fn start<R: Read + Send + 'static>(
        source: R,
        audio: Arc<AudioOut>,
        opts: PlayerOpts,
    ) -> Self {
        crate::init();
        audio.reset();
        let cancel = Arc::new(AtomicBool::new(false));
        let track_req = Arc::new(AtomicUsize::new(NO_REQUEST));
        let (ev_tx, events) = channel();
        let (net_tx, net_rx) = sync_channel::<Chunk>(NET_QUEUE);
        let (pkt_tx, pkt_rx) = sync_channel::<ff::Packet>(VIDEO_QUEUE);
        let (frame_tx, frames) = sync_channel::<Frame>(FRAME_QUEUE);
        let (setup_tx, setup_rx) = channel::<(Codec, Option<ff::codec::Parameters>)>();
        let net_error = Arc::new(Mutex::new(None));

        let mut threads = Vec::new();
        let c = cancel.clone();
        threads.push(spawn("tv-net", move || net_loop(source, net_tx, c)));

        let reader = QueueReader {
            rx: net_rx,
            cur: Vec::new(),
            pos: 0,
            cancel: cancel.clone(),
            error: net_error.clone(),
        };
        let (c, tr, ev) = (cancel.clone(), track_req.clone(), ev_tx.clone());
        let o = opts.clone();
        threads.push(spawn("tv-demux", move || {
            demux_loop(
                reader, audio, pkt_tx, setup_tx, ev, c, tr, o, net_error, None,
            )
        }));

        let c = cancel.clone();
        let discarded = Arc::new(AtomicU64::new(0));
        let d = discarded.clone();
        threads.push(spawn("tv-video", move || {
            video_loop(setup_rx, pkt_rx, frame_tx, ev_tx, c, opts, d)
        }));
        Self {
            discarded,
            cancel,
            track_req,
            threads,
            frames,
            events,
            seek: None,
        }
    }

    /// Play a source that can block between packets (the rewind ring or a recording).
    /// `open` is called once the stream isn't paused. `paused` is polled between
    /// packets: while set, nothing is read, so the ring can grow behind the playhead.
    ///
    /// The demuxer waits once about [`PACE_AUDIO`] is buffered, and a seek flushes this
    /// player instead of building a new one.
    pub fn start_shift<F>(
        open: F,
        paused: Arc<AtomicBool>,
        audio: Arc<AudioOut>,
        opts: PlayerOpts,
    ) -> Self
    where
        F: FnOnce(ShiftIo) -> io::Result<Box<dyn ReadSeek>> + Send + 'static,
    {
        crate::init();
        audio.reset();
        let cancel = Arc::new(AtomicBool::new(false));
        let track_req = Arc::new(AtomicUsize::new(NO_REQUEST));
        let (ev_tx, events) = channel();
        let (frame_tx, frames) = sync_channel::<Frame>(FRAME_QUEUE);
        let (setup_tx, setup_rx) = channel::<(Codec, Option<ff::codec::Parameters>)>();
        let net_error = Arc::new(Mutex::new(None));
        let seek = Arc::new(SeekCtrl {
            pos: Mutex::new(None),
            wake: Arc::new(AtomicBool::new(false)),
            armed: Arc::new(AtomicBool::new(false)),
            epoch: Arc::new(AtomicU64::new(1)),
            video: VidQ::new(),
        });

        let mut threads = Vec::new();
        let (c, tr, ev) = (cancel.clone(), track_req.clone(), ev_tx.clone());
        let o = opts.clone();
        let clock = Arc::clone(&audio);
        let seek_d = Arc::clone(&seek);
        threads.push(spawn("tv-demux", move || {
            while paused.load(Ordering::Relaxed) {
                if c.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            if c.load(Ordering::Relaxed) {
                return;
            }
            let reader = match open(ShiftIo {
                cancel: Arc::clone(&c),
                wake: Arc::clone(&seek_d.wake),
                armed: Arc::clone(&seek_d.armed),
            }) {
                Ok(r) => r,
                Err(e) => {
                    if !c.load(Ordering::Relaxed) {
                        let _ = ev.send(PlayerEvent::Stopped(StopReason::Failed(format!(
                            "can't read the stream: {e}"
                        ))));
                    }
                    return;
                }
            };
            demux_paced(
                reader, audio, setup_tx, ev, c, tr, o, net_error, paused, seek_d,
            );
        }));

        let c = cancel.clone();
        let discarded = Arc::new(AtomicU64::new(0));
        let d = discarded.clone();
        let seek_v = Arc::clone(&seek);
        threads.push(spawn("tv-video", move || {
            video_paced(setup_rx, seek_v, frame_tx, ev_tx, c, opts, d, clock)
        }));
        Self {
            discarded,
            cancel,
            track_req,
            threads,
            frames,
            events,
            seek: Some(seek),
        }
    }

    /// Seek a disk-backed player to a session offset. The decoder stays up; the demuxer
    /// flushes and continues from that byte. False when this player has no seek.
    pub fn request_seek(&self, pos: u64) -> bool {
        let Some(seek) = &self.seek else {
            return false;
        };
        // Bump before the demuxer notices, so the video thread drops pictures it already
        // decoded and the GUI does not resync onto them.
        seek.epoch.fetch_add(1, Ordering::SeqCst);
        seek.video.clear();
        *seek.pos.lock().unwrap_or_else(|e| e.into_inner()) = Some(pos);
        seek.wake.store(true, Ordering::SeqCst);
        true
    }

    /// Switch the audio track (index into the `Opened`/`Tracks` list). Video continues;
    /// the audio ring is flushed and refills (a short reprime of silence).
    pub fn set_track(&self, track: usize) {
        self.track_req.store(track, Ordering::Relaxed);
    }

    /// Ask the threads to stop (non-blocking). Close the source first to free the tuner.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(seek) = &self.seek {
            seek.wake.store(true, Ordering::SeqCst);
            seek.video.close();
        }
    }

    /// Decoded frames dropped because the consumer wasn't draining them (e.g. the window
    /// was hidden). Playback itself never waits for the consumer.
    pub fn frames_discarded(&self) -> u64 {
        self.discarded.load(Ordering::Relaxed)
    }

    /// True once every thread has finished.
    pub fn finished(&self) -> bool {
        self.threads.iter().all(|t| t.is_finished())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
        let threads = std::mem::take(&mut self.threads);
        // Join off the caller's thread: the GUI must never wait on a decoder.
        let _ = std::thread::Builder::new()
            .name("tv-join".into())
            .spawn(move || {
                for t in threads {
                    let _ = t.join();
                }
            });
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .expect("spawn player thread")
}

fn net_loop<R: Read>(mut source: R, tx: SyncSender<Chunk>, cancel: Arc<AtomicBool>) {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut buf = vec![0u8; 65_536];
        match source.read(&mut buf) {
            Ok(0) => return, // end: dropping `tx` tells the demuxer
            Ok(n) => {
                buf.truncate(n);
                if !send_blocking(&tx, Chunk::Data(buf), &cancel) {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let _ = send_blocking(&tx, Chunk::Error(e.to_string()), &cancel);
                return;
            }
        }
    }
}

/// Send on a bounded channel, waiting while it's full; false if cancelled or closed.
fn send_blocking<T>(tx: &SyncSender<T>, mut v: T, cancel: &AtomicBool) -> bool {
    loop {
        match tx.try_send(v) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(back)) => {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                v = back;
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// The track to start on: forced index, else the preferred language (not described
/// video), else the first that isn't described video, else the first.
pub fn default_track(
    tracks: &[Track],
    language: Option<&str>,
    forced: Option<usize>,
) -> Option<usize> {
    if let Some(i) = forced.filter(|i| *i < tracks.len()) {
        return Some(i);
    }
    let plain = |t: &Track| !t.visual_impaired;
    language
        .and_then(|l| {
            tracks
                .iter()
                .position(|t| plain(t) && t.language.as_deref() == Some(l))
        })
        .or_else(|| tracks.iter().position(plain))
        .or(if tracks.is_empty() { None } else { Some(0) })
}

#[allow(clippy::too_many_arguments)]
fn demux_loop<R: Read + Send + 'static>(
    reader: R,
    audio: Arc<AudioOut>,
    pkt_tx: SyncSender<ff::Packet>,
    setup_tx: Sender<(Codec, Option<ff::codec::Parameters>)>,
    ev: Sender<PlayerEvent>,
    cancel: Arc<AtomicBool>,
    track_req: Arc<AtomicUsize>,
    opts: PlayerOpts,
    net_error: Arc<Mutex<Option<String>>>,
    paused: Option<Arc<AtomicBool>>,
) {
    let stop_reason = |fallback: StopReason| -> StopReason {
        match net_error.lock().unwrap_or_else(|p| p.into_inner()).take() {
            Some(e) => StopReason::Lost(e),
            None => fallback,
        }
    };
    let mut d = match Demuxer::open(reader, cancel.clone()) {
        Ok(d) => d,
        Err(e) => {
            if !cancel.load(Ordering::Relaxed) {
                let _ = ev.send(PlayerEvent::Stopped(stop_reason(StopReason::Failed(
                    format!("can't read the stream: {e}"),
                ))));
            }
            return;
        }
    };
    let Some((codec, params)) = d.video() else {
        let _ = ev.send(PlayerEvent::Stopped(StopReason::Failed("no video".into())));
        return;
    };
    let _ = setup_tx.send((codec, Some(params)));
    let mut track = default_track(d.tracks(), opts.language.as_deref(), opts.track);
    if let Some(t) = track {
        d.select_track(t);
    }
    let open_audio = |d: &Demuxer, t: Option<usize>| -> Option<AudioDecoder> {
        let p = d.track_parameters(t?)?;
        match AudioDecoder::new(p) {
            Ok(a) => Some(a),
            Err(e) => {
                log::warn!("no sound: {e}");
                None
            }
        }
    };
    let mut adec = open_audio(&d, track);
    let _ = ev.send(PlayerEvent::Opened {
        codec,
        tracks: d.tracks().to_vec(),
        track,
    });
    let _ = ev.send(PlayerEvent::Audio(
        adec.as_ref()
            .and(track)
            .and_then(|t| d.tracks().get(t))
            .map(|t| t.codec.clone()),
    ));
    let mut audio_errors = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        if paused.as_ref().is_some_and(|p| p.load(Ordering::Relaxed)) {
            // Don't pull the ring while paused: that's the rewind window growing.
            std::thread::sleep(Duration::from_millis(30));
            continue;
        }
        let req = track_req.swap(NO_REQUEST, Ordering::Relaxed);
        if req != NO_REQUEST && Some(req) != track && d.select_track(req) {
            track = Some(req);
            audio.flush();
            adec = open_audio(&d, track);
            let _ = ev.send(PlayerEvent::Tracks {
                tracks: d.tracks().to_vec(),
                track,
            });
        }
        let p = match d.read() {
            Ok(Some(p)) => p,
            Ok(None) => {
                if !cancel.load(Ordering::Relaxed) {
                    let _ = ev.send(PlayerEvent::Stopped(stop_reason(StopReason::Ended)));
                }
                return;
            }
            Err(e) => {
                if !cancel.load(Ordering::Relaxed) {
                    let _ = ev.send(PlayerEvent::Stopped(stop_reason(StopReason::Lost(
                        e.to_string(),
                    ))));
                }
                return;
            }
        };
        if d.take_tracks_changed() {
            let new = d.selected_track();
            if new != track {
                track = new;
                adec = open_audio(&d, track);
            }
            let _ = ev.send(PlayerEvent::Tracks {
                tracks: d.tracks().to_vec(),
                track,
            });
        }
        match p.kind {
            PacketKind::Video => {
                if !send_blocking(&pkt_tx, p.packet, &cancel) {
                    return;
                }
            }
            PacketKind::Audio(_) => {
                if let Some(a) = adec.as_mut() {
                    match a.decode(&p.packet) {
                        Ok(pcm) => {
                            for x in &pcm {
                                if paused.is_some() {
                                    // The bytes are already on disk. Read them at the
                                    // speed the sound card plays, or a seek races
                                    // through the buffer and snaps back to live.
                                    while !audio.has_room() {
                                        if cancel.load(Ordering::Relaxed) {
                                            return;
                                        }
                                        let step = if paused
                                            .as_ref()
                                            .is_some_and(|p| p.load(Ordering::Relaxed))
                                        {
                                            30
                                        } else {
                                            10
                                        };
                                        std::thread::sleep(Duration::from_millis(step));
                                    }
                                    audio.push_keeping(x);
                                } else {
                                    audio.push(x);
                                }
                            }
                        }
                        Err(e) => {
                            audio_errors += 1;
                            if audio_errors == 1 {
                                log::debug!("audio decode error (continuing): {e}");
                            }
                        }
                    }
                }
            }
        }
    }
}

fn video_loop(
    setup: Receiver<(Codec, Option<ff::codec::Parameters>)>,
    pkts: Receiver<ff::Packet>,
    frames: SyncSender<Frame>,
    ev: Sender<PlayerEvent>,
    cancel: Arc<AtomicBool>,
    opts: PlayerOpts,
    discarded: Arc<AtomicU64>,
) {
    let Ok((codec, params)) = setup.recv() else {
        return;
    };
    let mut v = match VideoPipeline::new(codec, params, opts.hw, opts.deinterlace) {
        Ok(v) => v,
        Err(e) => {
            let _ = ev.send(PlayerEvent::Stopped(StopReason::Failed(format!(
                "can't decode {}: {e}",
                codec.name()
            ))));
            return;
        }
    };
    if let Some(hw) = v.hw_backend() {
        log::info!("video: {} via {hw}", codec.name());
    }
    let _ = ev.send(PlayerEvent::Decoder { hw: v.hw_backend() });
    let mut first = true;
    loop {
        let pkt = match pkts.recv_timeout(Duration::from_millis(250)) {
            Ok(p) => p,
            Err(RecvTimeoutError::Timeout) => {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let hw_before = v.hw_backend();
        let out = match v.push(&pkt) {
            Ok(o) => o,
            Err(e) => {
                let _ = ev.send(PlayerEvent::Stopped(StopReason::Failed(e.to_string())));
                return;
            }
        };
        if v.hw_backend() != hw_before {
            // Hardware decoding was given up: say so (the UI and logs show the path).
            let _ = ev.send(PlayerEvent::Decoder { hw: v.hw_backend() });
        }
        for f in out {
            if first {
                first = false;
                let _ = ev.send(PlayerEvent::FirstFrame { at: Instant::now() });
            }
            // Never wait for the GUI: a hidden or minimized window stops draining frames,
            // and blocking here would back up the packet queue, stop the demuxer (and with
            // it the sound) and leave the tuner's data unread. Drop the frame instead;
            // when the window is back, the presenter picks up the current picture.
            match frames.try_send(f) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    discarded.fetch_add(1, Ordering::Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
    }
}

/// Disk-backed demux: wait for the audio clock, and seek without reopening.
#[allow(clippy::too_many_arguments)]
fn demux_paced<R: Read + Seek + Send + 'static>(
    reader: R,
    audio: Arc<AudioOut>,
    setup_tx: Sender<(Codec, Option<ff::codec::Parameters>)>,
    ev: Sender<PlayerEvent>,
    cancel: Arc<AtomicBool>,
    track_req: Arc<AtomicUsize>,
    opts: PlayerOpts,
    net_error: Arc<Mutex<Option<String>>>,
    paused: Arc<AtomicBool>,
    seek: Arc<SeekCtrl>,
) {
    let stop_reason = |fallback: StopReason| -> StopReason {
        match net_error.lock().unwrap_or_else(|p| p.into_inner()).take() {
            Some(e) => StopReason::Lost(e),
            None => fallback,
        }
    };
    let mut d = match Demuxer::open_seekable(
        reader,
        Arc::clone(&cancel),
        Arc::clone(&seek.wake),
        Arc::clone(&seek.armed),
    ) {
        Ok(d) => d,
        Err(e) => {
            if !cancel.load(Ordering::Relaxed) {
                let _ = ev.send(PlayerEvent::Stopped(stop_reason(StopReason::Failed(
                    format!("can't read the stream: {e}"),
                ))));
            }
            return;
        }
    };
    // Seeks that arrived during the probe are taken below; arming first lets a seek
    // that arrives now interrupt the next blocked read.
    seek.armed.store(true, Ordering::SeqCst);
    let Some((codec, params)) = d.video() else {
        let _ = ev.send(PlayerEvent::Stopped(StopReason::Failed(
            "no video in this stream".into(),
        )));
        return;
    };
    if setup_tx.send((codec, Some(params))).is_err() {
        return;
    }
    let mut track = default_track(d.tracks(), opts.language.as_deref(), opts.track);
    if let Some(t) = track {
        d.select_track(t);
    }
    let open_audio = |d: &Demuxer, t: Option<usize>| -> Option<AudioDecoder> {
        let p = d.track_parameters(t?)?;
        match AudioDecoder::new(p) {
            Ok(a) => Some(a),
            Err(e) => {
                log::warn!("no sound: {e}");
                None
            }
        }
    };
    let mut adec = open_audio(&d, track);
    let _ = ev.send(PlayerEvent::Opened {
        codec,
        tracks: d.tracks().to_vec(),
        track,
    });
    let _ = ev.send(PlayerEvent::Audio(
        adec.as_ref()
            .and(track)
            .and_then(|t| d.tracks().get(t))
            .map(|t| t.codec.clone()),
    ));
    let mut audio_errors = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        if paused.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(30));
            continue;
        }
        if let Some(pos) = take_seek(&seek) {
            apply_seek(&mut d, &audio, &mut adec, pos);
            continue;
        }
        let req = track_req.swap(NO_REQUEST, Ordering::Relaxed);
        if req != NO_REQUEST && Some(req) != track && d.select_track(req) {
            track = Some(req);
            audio.flush();
            adec = open_audio(&d, track);
            let _ = ev.send(PlayerEvent::Tracks {
                tracks: d.tracks().to_vec(),
                track,
            });
        }
        // Read at the speed the sound card plays. A file would otherwise be decoded
        // in one burst and the audio ring would throw the beginning away.
        while !audio.paced_room() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            if seek.wake.load(Ordering::SeqCst) || paused.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if seek.wake.load(Ordering::SeqCst) || paused.load(Ordering::Relaxed) {
            continue;
        }
        let p = match d.read() {
            Ok(Some(p)) => p,
            Ok(None) => {
                if let Some(pos) = take_seek(&seek) {
                    apply_seek(&mut d, &audio, &mut adec, pos);
                    continue;
                }
                if !cancel.load(Ordering::Relaxed) {
                    let _ = ev.send(PlayerEvent::Stopped(stop_reason(StopReason::Ended)));
                }
                return;
            }
            Err(crate::Error::Ffmpeg(ff::Error::Exit)) => {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(pos) = take_seek(&seek) {
                    apply_seek(&mut d, &audio, &mut adec, pos);
                    continue;
                }
                if !cancel.load(Ordering::Relaxed) {
                    let _ = ev.send(PlayerEvent::Stopped(stop_reason(StopReason::Ended)));
                }
                return;
            }
            Err(e) => {
                if !cancel.load(Ordering::Relaxed) {
                    let _ = ev.send(PlayerEvent::Stopped(stop_reason(StopReason::Lost(
                        e.to_string(),
                    ))));
                }
                return;
            }
        };
        if seek.wake.load(Ordering::SeqCst) {
            continue;
        }
        if d.take_tracks_changed() {
            let new = d.selected_track();
            if new != track {
                track = new;
                adec = open_audio(&d, track);
            }
            let _ = ev.send(PlayerEvent::Tracks {
                tracks: d.tracks().to_vec(),
                track,
            });
        }
        match p.kind {
            PacketKind::Video => {
                let pts_us = p.packet.pts().map(|t| crate::deint::to_us(t, (1, 90_000)));
                let item = VidItem {
                    epoch: seek.epoch.load(Ordering::SeqCst),
                    pts_us,
                    pkt: p.packet,
                };
                if !seek.video.push(item, &cancel, &seek.wake) && !cancel.load(Ordering::Relaxed) {
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
            }
            PacketKind::Audio(_) => {
                if let Some(a) = adec.as_mut() {
                    match a.decode(&p.packet) {
                        Ok(pcm) => {
                            for x in &pcm {
                                while !audio.paced_room() {
                                    if cancel.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    if seek.wake.load(Ordering::SeqCst)
                                        || paused.load(Ordering::Relaxed)
                                    {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(10));
                                }
                                if seek.wake.load(Ordering::SeqCst)
                                    || paused.load(Ordering::Relaxed)
                                {
                                    break;
                                }
                                audio.push_keeping(x);
                            }
                        }
                        Err(e) => {
                            audio_errors += 1;
                            if audio_errors == 1 {
                                log::debug!("audio decode error (continuing): {e}");
                            }
                        }
                    }
                }
            }
        }
    }
}

fn take_seek(seek: &SeekCtrl) -> Option<u64> {
    let mut g = seek.pos.lock().unwrap_or_else(|e| e.into_inner());
    if !seek.wake.load(Ordering::SeqCst) {
        return None;
    }
    let pos = g.take();
    seek.wake.store(false, Ordering::SeqCst);
    pos
}

fn apply_seek(d: &mut Demuxer, audio: &AudioOut, adec: &mut Option<AudioDecoder>, pos: u64) {
    audio.flush();
    if let Some(a) = adec {
        a.flush();
    }
    if let Err(e) = d.seek_byte(pos) {
        log::warn!("seek failed, playback continues from here: {e}");
    }
}

#[allow(clippy::too_many_arguments)]
fn video_paced(
    setup: Receiver<(Codec, Option<ff::codec::Parameters>)>,
    seek: Arc<SeekCtrl>,
    frames: SyncSender<Frame>,
    ev: Sender<PlayerEvent>,
    cancel: Arc<AtomicBool>,
    opts: PlayerOpts,
    discarded: Arc<AtomicU64>,
    audio: Arc<AudioOut>,
) {
    let Ok((codec, params)) = setup.recv() else {
        return;
    };
    let mut v = match VideoPipeline::new(codec, params, opts.hw, opts.deinterlace) {
        Ok(v) => v,
        Err(e) => {
            let _ = ev.send(PlayerEvent::Stopped(StopReason::Failed(format!(
                "can't decode {}: {e}",
                codec.name()
            ))));
            return;
        }
    };
    if let Some(hw) = v.hw_backend() {
        log::info!("video: {} via {hw}", codec.name());
    }
    let _ = ev.send(PlayerEvent::Decoder { hw: v.hw_backend() });
    let mut seen = seek.epoch.load(Ordering::SeqCst);
    let mut first = true;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let now = seek.epoch.load(Ordering::SeqCst);
        if now != seen {
            v.discard();
            seen = now;
        }
        let Some(item) = seek.video.pop(&cancel) else {
            return;
        };
        let now = seek.epoch.load(Ordering::SeqCst);
        if now != seen || item.epoch != seen {
            v.discard();
            seen = now;
            continue;
        }
        let hw_before = v.hw_backend();
        let out = match v.push(&item.pkt) {
            Ok(o) => o,
            Err(e) => {
                let _ = ev.send(PlayerEvent::Stopped(StopReason::Failed(e.to_string())));
                return;
            }
        };
        if v.hw_backend() != hw_before {
            let _ = ev.send(PlayerEvent::Decoder { hw: v.hw_backend() });
        }
        let now = seek.epoch.load(Ordering::SeqCst);
        if now != seen {
            v.discard();
            seen = now;
            continue;
        }
        for f in out {
            match send_frame_paced(&frames, f, &cancel, &seek.epoch, seen, &audio) {
                FrameSend::Queued => {
                    if first {
                        first = false;
                        let _ = ev.send(PlayerEvent::FirstFrame { at: Instant::now() });
                    }
                }
                FrameSend::Dropped => {
                    // Late, or the window is not drawing (minimized, hidden): keep
                    // decoding so the demuxer, the sound, and the rewind reader move.
                    discarded.fetch_add(1, Ordering::Relaxed);
                }
                FrameSend::Stale => {
                    // A seek arrived before this picture reached the window.
                    discarded.fetch_add(1, Ordering::Relaxed);
                    v.discard();
                    seen = seek.epoch.load(Ordering::SeqCst);
                    break;
                }
                FrameSend::Closed => return,
            }
        }
    }
}

enum FrameSend {
    Queued,
    /// Nobody took it in time (a hidden window, or it was already late): dropped so
    /// the sound and the stream go on.
    Dropped,
    /// The seek epoch moved; the picture was not shown.
    Stale,
    /// The GUI dropped the frame channel, or playback was cancelled.
    Closed,
}

/// How often a full frame queue is retried. Pictures are due every 16.7 ms at 60 fps;
/// a long nap here leaves the GUI short of decoded pictures.
const FRAME_RETRY: Duration = Duration::from_millis(3);
/// A picture this far behind the sound would only be dropped by the GUI.
const FRAME_LATE_US: i64 = 50_000;
/// The GUI took nothing for this long while the sound plays: it isn't looking
/// (minimized or hidden). Drop instead of stalling the demuxer, which feeds the audio.
const FRAME_STUCK: Duration = Duration::from_millis(250);

/// Wait while the GUI's queue is full, but never stall playback behind it: a picture
/// that is late on the audio clock, or one the GUI hasn't made room for in
/// [`FRAME_STUCK`], is dropped. While the sound is on hold (pause, a seek), it waits.
///
/// A hidden or minimized window stops draining the frame queue. Waiting forever here
/// would stop this thread, the demuxer behind it, and the sound, and it would pin the
/// rewind reader so a recording of this channel stops once the buffer is full. Not
/// waiting at all drops pictures that are merely early (the demuxer reads about
/// 1.5 s ahead, the queue holds about 0.5 s), which judders. Cancel and a seek still
/// win: cancel ends the thread, and a moved seek epoch discards old pictures.
fn send_frame_paced(
    frames: &SyncSender<Frame>,
    frame: Frame,
    cancel: &AtomicBool,
    epoch: &AtomicU64,
    seen: u64,
    audio: &AudioOut,
) -> FrameSend {
    let mut frame = Some(frame);
    let since = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return FrameSend::Closed;
        }
        if epoch.load(Ordering::SeqCst) != seen {
            return FrameSend::Stale;
        }
        match frames.try_send(frame.take().expect("frame waiting")) {
            Ok(()) => return FrameSend::Queued,
            Err(TrySendError::Disconnected(_)) => return FrameSend::Closed,
            Err(TrySendError::Full(back)) => {
                let now = Instant::now();
                if !audio.held() {
                    // Far behind is not late but a new timeline (a splice, a loop):
                    // the presenter resynchronises on those, so they are kept.
                    let late = matches!(
                        (back.pts_us, audio.clock.now(now)),
                        (Some(p), Some(c)) if p < c - FRAME_LATE_US && p > c - crate::sync::JUMP
                    );
                    if late || now.saturating_duration_since(since) >= FRAME_STUCK {
                        return FrameSend::Dropped;
                    }
                }
                frame = Some(back);
                std::thread::sleep(FRAME_RETRY);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(lang: Option<&str>, vi: bool) -> Track {
        Track {
            stream: 0,
            language: lang.map(str::to_string),
            visual_impaired: vi,
            hearing_impaired: false,
            codec: "AC-3".into(),
            channels: 2,
        }
    }

    #[test]
    fn default_track_choice() {
        let tracks = [
            t(Some("eng"), true),
            t(Some("eng"), false),
            t(Some("spa"), false),
        ];
        assert_eq!(default_track(&tracks, None, None), Some(1));
        assert_eq!(default_track(&tracks, Some("spa"), None), Some(2));
        assert_eq!(default_track(&tracks, Some("fra"), None), Some(1));
        assert_eq!(default_track(&tracks, Some("spa"), Some(0)), Some(0));
        assert_eq!(default_track(&tracks[..1], None, None), Some(0));
        assert_eq!(default_track(&[], None, None), None);
    }

    fn tiny_frame() -> Frame {
        Frame {
            width: 2,
            height: 2,
            y: vec![16; 4],
            uv: vec![128; 2],
            color: crate::ColorSpace::Bt709,
            full_range: false,
            pts_us: Some(0),
            sar: (1, 1),
            hw: false,
            deinterlaced: false,
        }
    }

    /// A minimized window fills the picture queue and stops drawing. The send waits a
    /// little (the window may just be a frame behind), then drops so the demuxer keeps
    /// reading. Paused, it waits. A seek and cancel still win.
    #[test]
    fn paced_send_drops_when_the_window_stops_taking_pictures() {
        let (tx, rx) = sync_channel(FRAME_QUEUE);
        for _ in 0..FRAME_QUEUE {
            tx.send(tiny_frame()).unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let epoch = AtomicU64::new(0);
        let audio = AudioOut::new();
        let started = Instant::now();
        let dropped = send_frame_paced(&tx, tiny_frame(), &cancel, &epoch, 0, &audio);
        let waited = started.elapsed();
        assert!(matches!(dropped, FrameSend::Dropped));
        assert!(
            waited >= FRAME_STUCK && waited < FRAME_STUCK * 2,
            "waited {waited:?}"
        );
        // The queued pictures are still there; the dropped one was not added.
        assert_eq!(rx.try_iter().count(), FRAME_QUEUE);

        // A window one frame behind: room appears while it waits, nothing is dropped.
        for _ in 0..FRAME_QUEUE {
            tx.send(tiny_frame()).unwrap();
        }
        let taker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            let _ = rx.recv();
            rx
        });
        let queued = send_frame_paced(&tx, tiny_frame(), &cancel, &epoch, 0, &audio);
        assert!(matches!(queued, FrameSend::Queued));
        let rx = taker.join().unwrap();

        // Paused: no drop, however long; it ends only on cancel.
        audio.set_hold(true);
        let c = Arc::clone(&cancel);
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(FRAME_STUCK * 2);
            c.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let closed = send_frame_paced(&tx, tiny_frame(), &cancel, &epoch, 0, &audio);
        assert!(matches!(closed, FrameSend::Closed));
        assert!(started.elapsed() >= FRAME_STUCK * 2 - Duration::from_millis(20));
        stopper.join().unwrap();
        audio.set_hold(false);
        cancel.store(false, Ordering::Relaxed);

        epoch.store(1, Ordering::SeqCst);
        let stale = send_frame_paced(&tx, tiny_frame(), &cancel, &epoch, 0, &audio);
        assert!(matches!(stale, FrameSend::Stale));
        drop(rx);
    }
}
