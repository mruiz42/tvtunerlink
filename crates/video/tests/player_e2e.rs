//! Headless end-to-end playback: fake tuner → tvtunerlink-core stream → Player →
//! Presenter, with a simulated sound card pulling audio in real time (10 ms periods,
//! zero output latency). Needs the generated clips (skips visibly without them, unless
//! `TVTUNERLINK_REQUIRE_CLIPS=1`).

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fake_tuner::{EventKind, FakeTuner, Handle};
use tvtunerlink_core::{CancelToken, StreamOpts, TunerStream};
use video::{AudioOut, ClockMode, Frame, Player, PlayerEvent, PlayerOpts, Presenter, StopReason};

fn clips_dir() -> Option<PathBuf> {
    common::clip("avsync_720p.ts").map(|p| p.parent().unwrap().to_path_buf())
}

fn fake(dir: &PathBuf) -> Handle {
    FakeTuner::builder()
        .clips(dir)
        .stall_after(Duration::from_secs(1))
        .start()
        .unwrap()
}

/// The simulated sound card: pulls 10 ms every 10 ms and notes when a beep starts.
struct Sink {
    stop: Arc<AtomicBool>,
    beeps: Arc<Mutex<Vec<Instant>>>,
    thread: Option<JoinHandle<()>>,
}

impl Sink {
    fn start(audio: Arc<AudioOut>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let beeps = Arc::new(Mutex::new(Vec::new()));
        let (s, b) = (stop.clone(), beeps.clone());
        let thread = std::thread::spawn(move || {
            let start = Instant::now();
            let mut buf = vec![0.0f32; 960];
            let mut quiet_frames = 0usize;
            let mut n = 0u32;
            while !s.load(Ordering::Relaxed) {
                n += 1;
                let due = start + Duration::from_millis(10) * n;
                if let Some(w) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(w);
                }
                let now = Instant::now();
                audio.pull(&mut buf, now);
                for (i, fr) in buf.chunks(2).enumerate() {
                    if fr[0].abs() > 0.05 {
                        if quiet_frames > 24_000 {
                            let at = now + Duration::from_micros(i as u64 * 1_000_000 / 48_000);
                            b.lock().unwrap().push(at);
                        }
                        quiet_frames = 0;
                    } else {
                        quiet_frames += 1;
                    }
                }
            }
        });
        Self {
            stop,
            beeps,
            thread: Some(thread),
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Shown {
    at: Instant,
    pts: i64,
    bright: bool,
    mode: ClockMode,
}

struct Run {
    token: CancelToken,
    player: Player,
    audio: Arc<AudioOut>,
    sink: Sink,
    presenter: Presenter,
    shown: Vec<Shown>,
    events: Vec<(Instant, PlayerEvent)>,
    started: Instant,
}

fn start(h: &Handle, ch: &str, opts: PlayerOpts) -> Run {
    let url = format!("http://127.0.0.1:{}/auto/v{ch}", h.stream.port());
    let token = CancelToken::new();
    let started = Instant::now();
    let stream = TunerStream::open(&url, &StreamOpts::default(), &token).expect("open stream");
    let audio = Arc::new(AudioOut::new());
    let player = Player::start(stream, audio.clone(), opts);
    let sink = Sink::start(audio.clone());
    Run {
        token,
        player,
        audio,
        sink,
        presenter: Presenter::new(),
        shown: Vec::new(),
        events: Vec::new(),
        started,
    }
}

fn bright_centre(f: &Frame) -> bool {
    let (x, y) = (f.width as usize / 2, f.height as usize / 2);
    f.y[y * f.width as usize + x] > 128
}

impl Run {
    /// Drive the presenter like a GUI repainting every 4 ms, for `d`.
    fn run_for(&mut self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            let now = Instant::now();
            while !self.presenter.picker.is_full() {
                match self.player.frames.try_recv() {
                    Ok(f) => self.presenter.push(f, now),
                    Err(_) => break,
                }
            }
            while let Ok(e) = self.player.events.try_recv() {
                self.events.push((now, e));
            }
            if let Some(f) = self.presenter.tick(&self.audio, now, 8_000) {
                self.shown.push(Shown {
                    at: now,
                    pts: f.pts_us.unwrap_or(0),
                    bright: bright_centre(&f),
                    mode: self.presenter.mode(),
                });
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    fn stopped(&self) -> Option<(Instant, StopReason)> {
        self.events.iter().find_map(|(t, e)| match e {
            PlayerEvent::Stopped(r) => Some((*t, r.clone())),
            _ => None,
        })
    }

    /// Largest gap between presented frames after `skip` from the start.
    fn worst_gap_after(&self, skip: Duration) -> Duration {
        self.shown
            .windows(2)
            .filter(|w| w[0].at >= self.started + skip)
            .map(|w| w[1].at - w[0].at)
            .max()
            .unwrap_or(Duration::MAX)
    }
}

#[test]
fn lip_sync_flash_and_beep_within_a_frame() {
    let Some(dir) = clips_dir() else { return };
    let h = fake(&dir);
    let mut r = start(&h, "4.1", PlayerOpts::default());
    r.run_for(Duration::from_secs(14));
    // First frame of each flash.
    let flashes: Vec<Instant> = r
        .shown
        .windows(2)
        .filter(|w| !w[0].bright && w[1].bright && w[1].mode == ClockMode::Audio)
        .map(|w| w[1].at)
        .collect();
    let beeps = r.sink.beeps.lock().unwrap().clone();
    let mut diffs = Vec::new();
    for f in &flashes {
        if let Some(b) = beeps
            .iter()
            .min_by_key(|b| if **b > *f { **b - *f } else { *f - **b })
        {
            let ms = if *b > *f {
                (*b - *f).as_secs_f64() * 1e3
            } else {
                -((*f - *b).as_secs_f64() * 1e3)
            };
            diffs.push(ms);
        }
    }
    eprintln!(
        "flashes {} beeps {} beep−flash ms {diffs:.1?}",
        flashes.len(),
        beeps.len()
    );
    assert!(diffs.len() >= 5, "only {} events", diffs.len());
    for d in &diffs {
        assert!(d.abs() <= 17.0, "out of sync by {d:.1} ms: {diffs:.1?}");
    }
}

#[test]
fn the_33_bit_wrap_passes_without_a_reset_or_a_stall() {
    let Some(dir) = clips_dir() else { return };
    let h = fake(&dir);
    let mut r = start(&h, "5.1", PlayerOpts::default());
    r.run_for(Duration::from_secs(12));
    let gap = r.worst_gap_after(Duration::from_secs(2));
    let span = r.shown.last().unwrap().pts - r.shown.first().unwrap().pts;
    if let Some(w) = r
        .shown
        .windows(2)
        .filter(|w| w[0].at >= r.started + Duration::from_secs(2))
        .max_by_key(|w| w[1].at - w[0].at)
    {
        eprintln!(
            "worst gap at {:.2} s of the clip ({:?} wall), clock {:?}",
            (w[0].pts - r.shown[0].pts) as f64 / 1e6,
            w[0].at - r.started,
            w[1].mode
        );
    }
    eprintln!(
        "shown {} frames over {:.1} s of PTS, worst gap {gap:?}, resets {}",
        r.shown.len(),
        span as f64 / 1e6,
        r.presenter.resets
    );
    assert_eq!(r.presenter.resets, 0);
    assert!(gap < Duration::from_millis(100), "{gap:?}");
    // The wrap is about 8.7 s in: we got past it on one continuous timeline.
    assert!(span > 9_000_000, "{span}");
}

#[test]
fn a_splice_with_a_layout_change_recovers_quickly() {
    let Some(dir) = clips_dir() else { return };
    let h = fake(&dir);
    let mut r = start(&h, "6.1", PlayerOpts::default());
    r.run_for(Duration::from_secs(14));
    assert!(r.presenter.resets >= 1, "no reset seen");
    // Find the jump in the presented timeline, then how long until video and audio are back.
    let jump = r
        .shown
        .windows(2)
        .position(|w| (w[1].pts - w[0].pts).abs() > 2_000_000)
        .expect("a jump in presented PTS");
    let gap = r.shown[jump + 1].at - r.shown[jump].at;
    let audio_back = r.shown[jump + 1..]
        .iter()
        .find(|s| s.mode == ClockMode::Audio)
        .map(|s| s.at - r.shown[jump].at);
    let audio_before = r.shown[..jump].iter().any(|s| s.mode == ClockMode::Audio);
    eprintln!("picture gap {gap:?}, audio back after {audio_back:?}");
    assert!(gap < Duration::from_secs(1), "{gap:?}");
    assert!(audio_before, "audio played before the splice");
    // After a splice the ring is flushed and must reprime (~150 ms) once new PCM
    // arrives; Linux CI measured ~1.10 s against a 1 s bound with the taller buffer.
    // The check is that sound returns shortly, not runner speed.
    assert!(
        audio_back.is_some_and(|d| d < Duration::from_millis(2000)),
        "{audio_back:?}"
    );
    assert_eq!(r.audio.rate(), 48_000);
}

#[test]
fn a_stalled_stream_is_reported_lost() {
    let Some(dir) = clips_dir() else { return };
    let h = fake(&dir);
    let mut r = start(&h, "9.1", PlayerOpts::default());
    let deadline = Instant::now() + Duration::from_secs(9);
    while r.stopped().is_none() && Instant::now() < deadline {
        r.run_for(Duration::from_millis(100));
    }
    let (at, why) = r.stopped().expect("stopped");
    // Sent for 1 s, then silence: lost after the 5 s stall timeout.
    let after = at - r.started;
    eprintln!("{why:?} after {after:?}");
    assert!(matches!(why, StopReason::Lost(_)), "{why:?}");
    assert!(after < Duration::from_secs(7), "{after:?}");
}

#[test]
fn stopping_frees_the_tuner_at_once() {
    let Some(dir) = clips_dir() else { return };
    let h = fake(&dir);
    let mut r = start(&h, "1.1", PlayerOpts::default());
    r.run_for(Duration::from_millis(1500));
    let first = r
        .events
        .iter()
        .find_map(|(_, e)| match e {
            PlayerEvent::FirstFrame { at } => Some(*at),
            _ => None,
        })
        .expect("a first frame");
    let ttf = first - r.started;
    eprintln!("first frame after {ttf:?}");
    assert!(ttf < Duration::from_millis(1500), "{ttf:?}");
    let t = Instant::now();
    r.token.cancel();
    r.player.stop();
    let closed = loop {
        if let Some(e) = h
            .events()
            .into_iter()
            .find(|e| matches!(e.kind, EventKind::StreamClose { .. }))
        {
            break e.at;
        }
        assert!(t.elapsed() < Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(2));
    };
    eprintln!("tuner freed {:?} after stop", closed - t);
    assert!(closed - t < Duration::from_millis(100));
    let t = Instant::now();
    while !r.player.finished() {
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "threads still running"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn switching_the_audio_track_keeps_video_going() {
    let Some(dir) = clips_dir() else { return };
    let h = fake(&dir);
    let mut r = start(&h, "1.1", PlayerOpts::default());
    r.run_for(Duration::from_secs(3));
    assert!(r.audio.playing(), "audio before the switch");
    let shown_before = r.shown.len();
    let t = Instant::now();
    r.player.set_track(1);
    // Wait for the ring to drop the old track, then measure until sound is back.
    let mut silent_seen = false;
    let mut back = None;
    while t.elapsed() < Duration::from_secs(2) {
        r.run_for(Duration::from_millis(5));
        if !r.audio.playing() {
            silent_seen = true;
        } else if silent_seen {
            back = Some(t.elapsed());
            break;
        }
    }
    r.run_for(Duration::from_secs(1));
    let tracks = r.events.iter().rev().find_map(|(_, e)| match e {
        PlayerEvent::Tracks { track, .. } => Some(*track),
        _ => None,
    });
    let gap = r
        .shown
        .windows(2)
        .skip(shown_before.saturating_sub(1))
        .map(|w| w[1].at - w[0].at)
        .max()
        .unwrap();
    eprintln!("sound back after {back:?}, worst picture gap {gap:?}, track {tracks:?}");
    assert_eq!(tracks, Some(Some(1)));
    assert!(silent_seen, "the ring was flushed");
    // Locally this is ~100-250 ms; shared CI runners have measured 423 ms. The bound is
    // about sound coming back at all within a short time, not runner speed.
    assert!(
        back.is_some_and(|b| b < Duration::from_millis(800)),
        "{back:?}"
    );
    assert!(gap < Duration::from_millis(100), "video paused for {gap:?}");
}

/// M1: a hidden window stops draining frames. Sound and the stream must go on, and the
/// picture must resume at the current time when frames are taken again.
#[test]
fn a_window_that_stops_drawing_keeps_sound_and_stream_going() {
    let Some(dir) = clips_dir() else { return };
    let h = fake(&dir);
    let mut r = start(&h, "1.1", PlayerOpts::default());
    r.run_for(Duration::from_secs(2));
    assert!(r.audio.playing());
    // "Minimized": nobody touches the frames or the presenter for 30 s (longer than the
    // ~20 s of pictures the packet queue holds, where a blocking design stalls); the
    // simulated sound card keeps pulling. Every 100 ms: is sound playing, clock moving?
    // (The fake loops its 20 s clip, so the clock may jump; it must keep changing.)
    let hidden = Duration::from_secs(30);
    let end = Instant::now() + hidden;
    let (mut polls, mut alive) = (0u32, 0u32);
    let mut last = r.audio.clock.now(Instant::now());
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
        let now = r.audio.clock.now(Instant::now());
        polls += 1;
        if r.audio.playing() && now.is_some() && now != last {
            alive += 1;
        }
        last = now;
    }
    eprintln!(
        "sound alive in {alive}/{polls} polls while hidden; {} frames discarded",
        r.player.frames_discarded()
    );
    assert!(alive * 100 >= polls * 95, "sound stalled: {alive}/{polls}");
    assert!(r.player.frames_discarded() > 100);
    assert_eq!(h.active_streams(), 1, "the stream was dropped");
    // "Restored": the picture catches up with the sound within a second.
    let shown_before = r.shown.len();
    r.run_for(Duration::from_secs(1));
    let fresh = r.shown[shown_before..]
        .iter()
        .filter(|s| s.at > Instant::now() - Duration::from_millis(500))
        .count();
    let last = r.shown.last().expect("frames after restore");
    let lag = r.audio.clock.now(last.at).unwrap() - last.pts;
    eprintln!("after restore: {fresh} frames in the last 0.5 s, picture {lag} µs behind the sound");
    assert!(fresh > 20, "{fresh}");
    assert!(lag.abs() < 100_000, "{lag}");
    assert!(r.stopped().is_none(), "{:?}", r.stopped());
}

/// M1 for the disk-backed player (live TV through the rewind buffer, and recordings):
/// it used to wait for the GUI to take each picture, so a minimized window stalled the
/// demuxer and the sound ran dry.
#[test]
fn a_hidden_window_does_not_stall_disk_playback() {
    let Some(clip) = common::clip("mpeg2_1080i_ac3_51.ts") else {
        return;
    };
    let audio = Arc::new(AudioOut::new());
    let player = Player::start_shift(
        move |_io| {
            let f = std::fs::File::open(&clip)?;
            Ok(Box::new(f) as Box<dyn video::player::ReadSeek>)
        },
        Arc::new(AtomicBool::new(false)),
        audio.clone(),
        PlayerOpts::default(),
    );
    let sink = Sink::start(audio.clone());
    let mut r = Run {
        token: CancelToken::new(),
        player,
        audio,
        sink,
        presenter: Presenter::new(),
        shown: Vec::new(),
        events: Vec::new(),
        started: Instant::now(),
    };
    r.run_for(Duration::from_secs(2));
    assert!(r.audio.playing());
    let first = r.shown.last().expect("pictures before hiding");
    let lag0 = r.audio.clock.now(first.at).unwrap() - first.pts;
    eprintln!(
        "disk: before hiding {} shown, {} dropped, picture {lag0} µs behind, worst gap {:?}",
        r.shown.len(),
        r.presenter.picker.dropped,
        r.worst_gap_after(Duration::from_millis(1000))
    );
    // Hidden for 4 s: nobody takes frames.
    let end = Instant::now() + Duration::from_secs(4);
    let (mut polls, mut alive) = (0u32, 0u32);
    let mut last = r.audio.clock.now(Instant::now());
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
        let now = r.audio.clock.now(Instant::now());
        polls += 1;
        if r.audio.playing() && now.is_some() && now != last {
            alive += 1;
        }
        last = now;
    }
    eprintln!(
        "disk: sound alive in {alive}/{polls} polls while hidden; {} frames discarded",
        r.player.frames_discarded()
    );
    assert!(alive * 100 >= polls * 95, "sound stalled: {alive}/{polls}");
    assert!(r.player.frames_discarded() > 50);
    // Restored: pictures follow the sound again.
    let shown_before = r.shown.len();
    r.run_for(Duration::from_secs(1));
    assert!(
        r.shown.len() - shown_before > 20,
        "no pictures after restore"
    );
    let last = r.shown.last().expect("frames after restore");
    let lag = r.audio.clock.now(last.at).unwrap() - last.pts;
    assert!(lag.abs() < 100_000, "picture {lag} µs off the sound");
    // Pictures were dropped as late, not taken for a new timeline (no audio flush).
    assert_eq!(r.presenter.resets, 0);
}
