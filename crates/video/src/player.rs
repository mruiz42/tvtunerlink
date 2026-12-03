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

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError, channel, sync_channel,
};
use std::sync::{Arc, Mutex};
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
        }
    }

    /// Play a source that can block between packets (the rewind ring). `open` is called
    /// once the stream isn't paused, and receives the cancel flag the reader must watch.
    /// `paused` is polled between packets: while set, nothing is read, so the ring can
    /// grow behind the playhead.
    pub fn start_shift<F>(
        open: F,
        paused: Arc<AtomicBool>,
        audio: Arc<AudioOut>,
        opts: PlayerOpts,
    ) -> Self
    where
        F: FnOnce(Arc<AtomicBool>) -> io::Result<Box<dyn Read + Send>> + Send + 'static,
    {
        crate::init();
        audio.reset();
        let cancel = Arc::new(AtomicBool::new(false));
        let track_req = Arc::new(AtomicUsize::new(NO_REQUEST));
        let (ev_tx, events) = channel();
        let (pkt_tx, pkt_rx) = sync_channel::<ff::Packet>(VIDEO_QUEUE);
        let (frame_tx, frames) = sync_channel::<Frame>(FRAME_QUEUE);
        let (setup_tx, setup_rx) = channel::<(Codec, Option<ff::codec::Parameters>)>();
        let net_error = Arc::new(Mutex::new(None));

        let mut threads = Vec::new();
        let (c, tr, ev) = (cancel.clone(), track_req.clone(), ev_tx.clone());
        let o = opts.clone();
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
            let reader = match open(c.clone()) {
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
            demux_loop(
                reader,
                audio,
                pkt_tx,
                setup_tx,
                ev,
                c,
                tr,
                o,
                net_error,
                Some(paused),
            );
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
        }
    }

    /// Switch the audio track (index into the `Opened`/`Tracks` list). Video continues;
    /// the audio ring is flushed and refills (a short reprime of silence).
    pub fn set_track(&self, track: usize) {
        self.track_req.store(track, Ordering::Relaxed);
    }

    /// Ask the threads to stop (non-blocking). Close the source first to free the tuner.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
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
}
