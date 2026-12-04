//! Audio-led A/V sync.
//!
//! Tuner audio and video share one 90 kHz timeline (MPEG-TS PTS). The sound card plays at
//! its own pace, so the audio is the master: video frames are shown when the *audio
//! clock* (the PTS of the sound being heard now) reaches them.
//!
//! - [`AudioRing`]: decoded PCM tagged with PTS, between the decoder and the device. It
//!   starts playing at [`AUDIO_TARGET`] buffered and keeps the level near that by dropping
//!   or repeating one sample frame in a thousand (0.1 %, inaudible) when outside
//!   ±[`AUDIO_BAND`], which absorbs the broadcaster/sound-card clock drift. The level
//!   used for that is averaged over about 8 s: live tuners deliver audio in bursts
//!   (measured on the FLEX DUO: a ~150 ms sawtooth every few seconds), and the instant
//!   level would make it chase them. The target is tall enough that a trough of that
//!   sawtooth does not empty the ring (a brief underrun would mute, bridge the picture,
//!   then catch up). Over 1 s (only after a stall) it drops down to the target.
//! - [`AudioOut`]: the ring plus the [`AudioClock`] the output callback publishes, shared
//!   by the player (pushes) and the audio device (pulls).
//! - [`FramePicker`]: of the decoded frames, the one to show for a clock value; late
//!   frames are dropped.
//! - [`Presenter`]: chooses the clock. Audio when it plays; a wall clock while it refills
//!   (track switch) or when there is no audio at all (after 1.5 s without PCM); the first
//!   picture as a still before any clock runs; and a reset when timestamps jump by more
//!   than 2 s (a splice or a looped clip).

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{Frame, Pcm};

/// Buffered audio before playback starts, and the level drift control aims for.
///
/// Sized above the HDHomeRun audio burst sawtooth (~150 ms every few seconds): a 200 ms
/// target left troughs close enough to empty the ring that the picture briefly bridged
/// and then skipped to catch up.
pub const AUDIO_TARGET: Duration = Duration::from_millis(400);
/// Drift control acts only outside target ± this.
pub const AUDIO_BAND: Duration = Duration::from_millis(150);
/// After a mid-stream underrun, resume once this much is buffered (a shorter hitch than
/// waiting for a full cold-start fill).
const REPRIME: Duration = Duration::from_millis(150);
/// More than this buffered means we fell behind (a stall): drop back to the target.
pub const AUDIO_CAP: Duration = Duration::from_secs(1);
/// Disk-backed playback (live-with-buffer, seek, a recording) waits once this much
/// audio is buffered. The sound card then drains it at 1×. Cutting the front would
/// skip ahead through a rewind.
pub const PACE_AUDIO: Duration = Duration::from_millis(1500);
/// For this long after playback starts, audio above target + band is trimmed to that at
/// once: the probe's backlog arrives in one burst right after the start (measured: up
/// to ~230 ms extra on an SD channel), nothing has been heard yet so the cut is inaudible,
/// and 0.1 % drift control would take minutes. Down to target + band, not the target,
/// to leave room for the bursts.
const STARTUP_TRIM: Duration = Duration::from_secs(2);
/// Most audio skipped to line a restart up with the bridge clock; beyond this the audio
/// is genuinely late, and is played rather than held off.
pub const RESUME_SKIP_MAX: Duration = Duration::from_millis(500);
/// Time constant of the averaged level drift control uses.
const LEVEL_AVERAGE: Duration = Duration::from_secs(8);
/// One sample frame is dropped or repeated per this many while correcting drift.
const DRIFT_EVERY: u64 = 1000;
/// Timestamps further than this from the clock mean a discontinuity.
pub const JUMP: i64 = 2_000_000;
/// The GUI normally ticks every display refresh; a longer pause means it was hidden.
const TICK_GAP: Duration = Duration::from_millis(300);
/// How far before the last shown picture the backlog of a hidden window may start.
const STALE_MARGIN: i64 = 1_000_000;
/// How long after the window returns its backlog is still being drained.
const STALE_FOR: Duration = Duration::from_secs(3);
/// Without any PCM this long after the first picture, video runs on the wall clock.
pub const AUDIO_WAIT: Duration = Duration::from_millis(1500);

struct Chunk {
    pts_us: Option<i64>,
    samples: Vec<f32>,
    /// Next sample index (interleaved) to pull.
    pos: usize,
}

/// Interleaved stereo PCM with timestamps, pulled by the output device.
pub struct AudioRing {
    rate: u32,
    chunks: VecDeque<Chunk>,
    /// Sample frames buffered.
    frames: u64,
    filling: bool,
    /// Frames pulled since the last drift correction.
    since_fix: u64,
    /// PTS of the next sample to pull, if known.
    next_pts: Option<i64>,
    /// Sample frames played since playback (re)started.
    played: u64,
    /// True after the ring has left the filling state at least once (mid-stream underruns
    /// reprime faster than a cold start).
    had_played: bool,
    /// The resume skip was done for this refill (it happens once: the bridge clock moves
    /// on in real time, and skipping on every pull could keep the ring from ever filling).
    resume_done: bool,
    /// Buffered sample frames, averaged over [`LEVEL_AVERAGE`].
    avg_frames: f64,
    /// Sample frames dropped / repeated by drift control (for stats and tests).
    pub dropped: u64,
    /// Times the ring ran dry while playing (a hitch in the sound).
    pub underruns: u64,
    pub repeated: u64,
}

impl Default for AudioRing {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioRing {
    pub fn new() -> Self {
        Self {
            rate: 0,
            chunks: VecDeque::new(),
            frames: 0,
            filling: true,
            since_fix: 0,
            next_pts: None,
            played: 0,
            had_played: false,
            resume_done: false,
            avg_frames: 0.0,
            dropped: 0,
            underruns: 0,
            repeated: 0,
        }
    }

    fn frames_for(&self, d: Duration) -> u64 {
        (d.as_secs_f64() * f64::from(self.rate)) as u64
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Buffered audio.
    pub fn level(&self) -> Duration {
        if self.rate == 0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(self.frames as f64 / f64::from(self.rate))
    }

    /// True while playing (not filling up).
    pub fn playing(&self) -> bool {
        !self.filling
    }

    /// Drop everything and start filling again.
    pub fn clear(&mut self) {
        self.resume_done = false;
        self.chunks.clear();
        self.frames = 0;
        self.filling = true;
        self.next_pts = None;
    }

    /// Add decoded audio. A new sample rate starts over.
    pub fn push(&mut self, pcm: &Pcm) {
        if pcm.rate == 0 || pcm.channels != 2 || pcm.samples.is_empty() {
            return;
        }
        if pcm.rate != self.rate {
            self.clear();
            self.rate = pcm.rate;
        }
        self.frames += (pcm.samples.len() / 2) as u64;
        self.chunks.push_back(Chunk {
            pts_us: pcm.pts_us,
            samples: pcm.samples.clone(),
            pos: 0,
        });
        let target = self.frames_for(AUDIO_TARGET);
        let high = target + self.frames_for(AUDIO_BAND);
        let starting = !self.filling && self.played < self.frames_for(STARTUP_TRIM);
        if self.frames > self.frames_for(AUDIO_CAP) {
            self.skip(self.frames - target);
            self.avg_frames = self.frames as f64;
        } else if starting && self.frames > high {
            self.skip(self.frames - high);
            self.avg_frames = self.frames as f64;
        }
    }

    /// Like [`AudioRing::push`], but never drops the front.
    ///
    /// A rewind seek or a recording can be read far faster than realtime. Dropping the
    /// front there skips ahead through the buffer (the picture races, then settles on
    /// the live edge). The caller waits until [`AudioOut::has_room`] instead.
    pub fn push_keeping(&mut self, pcm: &Pcm) {
        if pcm.rate == 0 || pcm.channels != 2 || pcm.samples.is_empty() {
            return;
        }
        if pcm.rate != self.rate {
            self.clear();
            self.rate = pcm.rate;
        }
        self.frames += (pcm.samples.len() / 2) as u64;
        self.chunks.push_back(Chunk {
            pts_us: pcm.pts_us,
            samples: pcm.samples.clone(),
            pos: 0,
        });
    }

    /// Drop `n` sample frames from the front.
    fn skip(&mut self, mut n: u64) {
        while n > 0 {
            let Some(c) = self.chunks.front_mut() else {
                break;
            };
            let left = ((c.samples.len() - c.pos) / 2) as u64;
            let take = left.min(n);
            c.pos += take as usize * 2;
            n -= take;
            self.frames -= take;
            if c.pos >= c.samples.len() {
                self.chunks.pop_front();
            }
        }
        self.update_next_pts();
    }

    fn update_next_pts(&mut self) {
        self.next_pts = self.chunks.front().and_then(|c| {
            c.pts_us
                .map(|p| p + (c.pos / 2) as i64 * 1_000_000 / i64::from(self.rate.max(1)))
        });
    }

    /// Fill `out` (interleaved stereo) with the next samples, silence while filling.
    /// Returns the PTS of the first sample written, or `None` if silence was written.
    pub fn pull(&mut self, out: &mut [f32]) -> Option<i64> {
        self.pull_from(out, None)
    }

    /// Like [`AudioRing::pull`]; when playback (re)starts, samples before `resume_pts`
    /// are skipped first (at most [`RESUME_SKIP_MAX`]), so the sound picks up where the
    /// picture's bridge clock already is, instead of stepping the clock back.
    pub fn pull_from(&mut self, out: &mut [f32], resume_pts: Option<i64>) -> Option<i64> {
        if self.frames == 0 && !self.filling {
            self.filling = true;
            self.underruns += 1;
        }
        if self.filling
            && !self.resume_done
            && let Some(floor) = resume_pts
        {
            self.update_next_pts();
            if let Some(next) = self.next_pts {
                self.resume_done = true;
                let ahead_us = floor - next;
                if ahead_us > 0 && ahead_us <= RESUME_SKIP_MAX.as_micros() as i64 {
                    let n = (ahead_us as u64 * u64::from(self.rate) / 1_000_000).min(self.frames);
                    self.skip(n);
                }
            }
        }
        // Cold start waits for the full target. A bridge resume or a mid-stream underrun
        // primes sooner so the hitch stays short; drift control then rebuilds toward the
        // target.
        let start = if self.had_played || resume_pts.is_some() {
            REPRIME
        } else {
            AUDIO_TARGET
        };
        if self.filling && self.rate > 0 && self.frames >= self.frames_for(start) {
            self.filling = false;
            self.had_played = true;
            self.since_fix = 0;
            self.played = 0;
            self.resume_done = false;
            self.avg_frames = self.frames as f64;
        }
        if self.filling {
            out.fill(0.0);
            return None;
        }
        self.update_next_pts();
        let first = self.next_pts;
        let target = self.frames_for(AUDIO_TARGET) as f64;
        let band = self.frames_for(AUDIO_BAND) as f64;
        let alpha = (out.len() / 2) as f64 / (LEVEL_AVERAGE.as_secs_f64() * f64::from(self.rate));
        self.avg_frames += (self.frames as f64 - self.avg_frames) * alpha.min(1.0);
        let mut i = 0;
        while i + 1 < out.len() {
            let Some(c) = self.chunks.front_mut() else {
                out[i..].fill(0.0);
                self.filling = true;
                self.underruns += 1;
                break;
            };
            out[i] = c.samples[c.pos];
            out[i + 1] = c.samples[c.pos + 1];
            i += 2;
            self.since_fix += 1;
            self.played += 1;
            let mut advance = true;
            if self.since_fix >= DRIFT_EVERY {
                self.since_fix = 0;
                if self.avg_frames > target + band {
                    // Too much buffered (the source runs fast): skip one extra frame.
                    c.pos += 2;
                    self.frames -= 1;
                    self.dropped += 1;
                } else if self.avg_frames < target - band {
                    // Too little (the source runs slow): play this frame twice.
                    advance = false;
                    self.repeated += 1;
                }
            }
            if advance && c.pos < c.samples.len() {
                c.pos += 2;
                self.frames -= 1;
            }
            if c.pos >= c.samples.len() {
                self.chunks.pop_front();
            }
        }
        self.update_next_pts();
        first
    }
}

/// The audio clock: published by the output callback, read by the video side.
#[derive(Default)]
pub struct AudioClock {
    point: Mutex<Option<(i64, Instant)>>,
    /// Output latency (device buffer), µs.
    latency_us: AtomicI64,
    /// User "Audio delay" setting, µs (positive: the sound comes later, e.g. Bluetooth).
    offset_us: AtomicI64,
    /// Longest gap between publishes worth interpolating over, µs.
    period_us: AtomicI64,
}

impl AudioClock {
    /// `pts_us` is the PTS of the first sample just handed to the device, at `at`.
    pub fn publish(&self, pts_us: Option<i64>, at: Instant) {
        *self.point.lock().unwrap_or_else(|e| e.into_inner()) = pts_us.map(|p| (p, at));
    }

    pub fn set_latency(&self, d: Duration) {
        self.latency_us
            .store(d.as_micros() as i64, Ordering::Relaxed);
    }

    pub fn set_offset_ms(&self, ms: i32) {
        self.offset_us
            .store(i64::from(ms) * 1000, Ordering::Relaxed);
    }

    /// Device latency plus the user's offset, µs: what `now` subtracts from the PTS.
    pub fn delay_us(&self) -> i64 {
        self.latency_us.load(Ordering::Relaxed) + self.offset_us.load(Ordering::Relaxed)
    }

    /// How long a publish stays valid for interpolation. Must cover a late device
    /// callback; too short freezes the picture then snaps when audio publishes again.
    pub fn set_period(&self, d: Duration) {
        self.period_us
            .store(d.as_micros() as i64, Ordering::Relaxed);
    }

    /// The PTS being heard at `now`, or `None` while no audio plays.
    pub fn now(&self, now: Instant) -> Option<i64> {
        let (pts, at) = (*self.point.lock().unwrap_or_else(|e| e.into_inner()))?;
        let period = match self.period_us.load(Ordering::Relaxed) {
            0 => 250_000,
            p => p,
        };
        let since = (now.saturating_duration_since(at).as_micros() as i64).min(period);
        Some(
            pts - self.latency_us.load(Ordering::Relaxed) - self.offset_us.load(Ordering::Relaxed)
                + since,
        )
    }
}

/// The ring and the clock, shared by the player and the output device.
pub struct AudioOut {
    ring: Mutex<AudioRing>,
    pub clock: AudioClock,
    /// Sample rate the ring holds (0 before any audio), for the device to follow.
    rate: AtomicU32,
    /// Bumped on every flush, so stale state can be told apart.
    epoch: AtomicU64,
    /// PTS the sound should resume from after a refill (`i64::MIN`: none), set by the
    /// presenter while it bridges.
    resume_pts: AtomicI64,
    /// Pause / a frozen rewind spot: pull silence and leave the clock where it is, so
    /// the picture doesn't freewheel ahead of a stream nobody is reading.
    hold: AtomicBool,
}

impl Default for AudioOut {
    fn default() -> Self {
        Self {
            ring: Mutex::default(),
            clock: AudioClock::default(),
            rate: AtomicU32::new(0),
            epoch: AtomicU64::new(0),
            resume_pts: AtomicI64::new(i64::MIN),
            hold: AtomicBool::new(false),
        }
    }
}

impl AudioOut {
    pub fn new() -> Self {
        Self::default()
    }

    fn ring(&self) -> std::sync::MutexGuard<'_, AudioRing> {
        self.ring.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Player side: add decoded audio. A burst past [`AUDIO_CAP`] drops the front so a
    /// live tuner can catch the broadcast after a stall.
    pub fn push(&self, pcm: &Pcm) {
        let mut r = self.ring();
        r.push(pcm);
        self.rate.store(r.rate(), Ordering::Relaxed);
    }

    /// Add decoded audio without discarding anything already buffered.
    pub fn push_keeping(&self, pcm: &Pcm) {
        let mut r = self.ring();
        r.push_keeping(pcm);
        self.rate.store(r.rate(), Ordering::Relaxed);
    }

    /// False when the ring is at the drift band. A paced reader waits, instead of
    /// pushing more and letting [`AudioRing::push`] throw away the beginning.
    pub fn has_room(&self) -> bool {
        let r = self.ring();
        r.rate() == 0 || r.level() < AUDIO_TARGET + AUDIO_BAND
    }

    /// False once a disk-backed stream has about [`PACE_AUDIO`] buffered. The demuxer
    /// waits on this so a file is played at 1×.
    pub fn paced_room(&self) -> bool {
        let r = self.ring();
        r.rate() == 0 || r.level() < PACE_AUDIO
    }

    /// Drop buffered audio (track switch, discontinuity, stop). The clock stops until
    /// the ring has filled again.
    pub fn flush(&self) {
        self.resume_pts.store(i64::MIN, Ordering::Relaxed);
        self.ring().clear();
        self.clock.publish(None, Instant::now());
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Forget everything, including the sample rate (a new channel).
    pub fn reset(&self) {
        self.hold.store(false, Ordering::Relaxed);
        self.resume_pts.store(i64::MIN, Ordering::Relaxed);
        *self.ring() = AudioRing::new();
        self.rate.store(0, Ordering::Relaxed);
        self.clock.publish(None, Instant::now());
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Freeze the clock (pause, or the gap while a seek reopens the stream).
    pub fn set_hold(&self, hold: bool) {
        self.hold.store(hold, Ordering::Relaxed);
    }

    pub fn held(&self) -> bool {
        self.hold.load(Ordering::Relaxed)
    }

    /// Device side: fill `out` and publish the clock. Silence while filling.
    ///
    /// After playback has started, a brief underrun keeps the last clock freewheeling
    /// instead of publishing `None` (which froze the picture, then snapped forward when
    /// sound returned — felt like slowing down and catching up). New audio is skipped up
    /// to the freewheel point so the timeline does not jump backward either.
    pub fn pull(&self, out: &mut [f32], now: Instant) {
        if self.hold.load(Ordering::Relaxed) {
            out.fill(0.0);
            return;
        }
        let explicit = match self.resume_pts.load(Ordering::Relaxed) {
            i64::MIN => None,
            p => Some(p),
        };
        let (pts, had_played) = {
            let mut ring = self.ring();
            // Align a mid-stream reprime to the freewheeling clock (Presenter only sets
            // resume_pts while Bridging; we stay in Audio mode on soft underruns).
            let resume = explicit.or_else(|| {
                if ring.filling && ring.had_played {
                    self.clock
                        .now(now)
                        .map(|heard| heard + self.clock.delay_us())
                } else {
                    None
                }
            });
            let pts = ring.pull_from(out, resume);
            (pts, ring.had_played)
        };
        match pts {
            Some(p) => self.clock.publish(Some(p), now),
            None if had_played => {
                // Refresh an extrapolated publish so the freewheel period does not expire
                // mid-gap.
                if let Some(heard) = self.clock.now(now) {
                    self.clock.publish(Some(heard + self.clock.delay_us()), now);
                }
            }
            None => self.clock.publish(None, now),
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }

    pub fn playing(&self) -> bool {
        self.ring().playing()
    }

    pub fn level(&self) -> Duration {
        self.ring().level()
    }

    /// While the picture bridges a refill: resume the sound at this PTS (`None` clears).
    pub fn set_resume_pts(&self, pts: Option<i64>) {
        self.resume_pts
            .store(pts.unwrap_or(i64::MIN), Ordering::Relaxed);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// Times the sound ran dry mid-stream since this channel started.
    pub fn underruns(&self) -> u64 {
        self.ring().underruns
    }

    /// (dropped, repeated) sample frames by drift control.
    pub fn drift_stats(&self) -> (u64, u64) {
        let r = self.ring();
        (r.dropped, r.repeated)
    }
}

/// A clock that just runs: `pts` at `at`, then real time.
#[derive(Debug, Clone, Copy)]
pub struct WallClock {
    pts_us: i64,
    at: Instant,
}

impl WallClock {
    pub fn new(pts_us: i64, at: Instant) -> Self {
        Self { pts_us, at }
    }
    pub fn now(&self, now: Instant) -> i64 {
        self.pts_us + now.saturating_duration_since(self.at).as_micros() as i64
    }
}

/// Anything that says which PTS is "now" (the audio clock, or a wall clock).
pub trait MasterClock {
    fn now_us(&self, now: Instant) -> Option<i64>;
}

impl MasterClock for AudioClock {
    fn now_us(&self, now: Instant) -> Option<i64> {
        self.now(now)
    }
}

impl MasterClock for WallClock {
    fn now_us(&self, now: Instant) -> Option<i64> {
        Some(WallClock::now(self, now))
    }
}

/// Decoded frames waiting to be shown, and the choice of which one is due.
#[derive(Default)]
pub struct FramePicker {
    queue: VecDeque<Frame>,
    pub presented: u64,
    pub dropped: u64,
}

/// Most frames held; beyond this the producer waits (backpressure).
pub const PICKER_CAPACITY: usize = 24;

impl FramePicker {
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn is_full(&self) -> bool {
        self.queue.len() >= PICKER_CAPACITY
    }
    pub fn clear(&mut self) {
        self.queue.clear();
    }
    pub fn head_pts(&self) -> Option<i64> {
        self.queue.front().and_then(|f| f.pts_us)
    }

    /// Add a frame (kept in PTS order; frames without PTS go last).
    pub fn push(&mut self, f: Frame) {
        let p = f.pts_us.unwrap_or(i64::MAX);
        let at = self
            .queue
            .iter()
            .rposition(|q| q.pts_us.unwrap_or(i64::MAX) <= p)
            .map_or(0, |i| i + 1);
        self.queue.insert(at, f);
    }

    /// Take the first frame, whatever its time (the still shown before a clock runs).
    pub fn take_first(&mut self) -> Option<Frame> {
        let f = self.queue.pop_front()?;
        self.presented += 1;
        Some(f)
    }

    /// The frame to show at `clock`: the newest with `pts ≤ clock + slack`. Older due
    /// frames are dropped (counted). `slack` is about half a display refresh.
    pub fn pick(&mut self, clock: i64, slack: i64) -> Option<Frame> {
        let mut best = None;
        while let Some(f) = self.queue.front() {
            let due = f.pts_us.is_none_or(|p| p <= clock + slack);
            if !due {
                break;
            }
            if best.is_some() {
                self.dropped += 1;
            }
            best = self.queue.pop_front();
        }
        if best.is_some() {
            self.presented += 1;
        }
        best
    }

    /// Drop queued frames whose PTS is in `[lo, hi)` (counted as dropped).
    pub fn drop_between(&mut self, lo: i64, hi: i64) -> usize {
        let mut n = 0;
        while let Some(p) = self.head_pts()
            && p >= lo
            && p < hi
        {
            self.queue.pop_front();
            self.dropped += 1;
            n += 1;
        }
        n
    }

    /// Microseconds until the next frame is due at `clock` (for scheduling a repaint).
    pub fn next_due_in(&self, clock: i64) -> Option<i64> {
        self.head_pts().map(|p| (p - clock).max(0))
    }
}

/// Which clock drives the video right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockMode {
    /// Nothing runs yet: the first picture is shown as a still.
    Still,
    Audio,
    /// Audio refilling (track switch, discontinuity): video continues on real time.
    Bridge,
    /// No audio at all: the "No sound" case.
    Wall,
}

/// Picks the frame to show at each repaint: [`FramePicker`] plus the clock choice.
pub struct Presenter {
    pub picker: FramePicker,
    mode: ClockMode,
    wall: Option<WallClock>,
    first_frame_at: Option<Instant>,
    audio_seen: bool,
    shown_any: bool,
    last_clock: Option<(i64, Instant)>,
    /// The current bridge started at a timestamp jump (no audio to line up with).
    bridge_from_jump: bool,
    /// After the GUI stopped ticking (minimized), pictures with PTS in `[lo, hi)` are
    /// the backlog from while nobody looked: late, not a new timeline. Until the instant.
    stale: Option<(i64, i64, Instant)>,
    pub resets: u64,
}

impl Default for Presenter {
    fn default() -> Self {
        Self::new()
    }
}

impl Presenter {
    pub fn new() -> Self {
        Self {
            picker: FramePicker::default(),
            mode: ClockMode::Still,
            wall: None,
            first_frame_at: None,
            audio_seen: false,
            shown_any: false,
            last_clock: None,
            bridge_from_jump: false,
            stale: None,
            resets: 0,
        }
    }

    pub fn mode(&self) -> ClockMode {
        self.mode
    }

    /// True when video plays without sound (no audio track, or none decodable).
    pub fn no_sound(&self) -> bool {
        self.mode == ClockMode::Wall
    }

    /// The clock value last used, for stats.
    pub fn clock(&self) -> Option<i64> {
        self.last_clock.map(|c| c.0)
    }

    pub fn push(&mut self, f: Frame, now: Instant) {
        self.first_frame_at.get_or_insert(now);
        self.picker.push(f);
    }

    /// The frame to show now, if a new one is due. `audio` is the device side.
    pub fn tick(&mut self, audio: &AudioOut, now: Instant, slack_us: i64) -> Option<Frame> {
        let audio_now = audio.clock.now(now);
        if audio_now.is_some() {
            self.audio_seen = true;
        }
        let clock = match audio_now {
            Some(c) => {
                self.mode = ClockMode::Audio;
                Some(c)
            }
            None if self.audio_seen && self.last_clock.is_some() => {
                // Audio refilling: keep time from where it was.
                self.mode = ClockMode::Bridge;
                let (c, at) = self.last_clock.expect("checked");
                Some(c + now.saturating_duration_since(at).as_micros() as i64)
            }
            None if !self.audio_seen
                && self
                    .first_frame_at
                    .is_some_and(|t| now.saturating_duration_since(t) >= AUDIO_WAIT) =>
            {
                self.mode = ClockMode::Wall;
                let head = self.picker.head_pts();
                let w = *self.wall.get_or_insert_with(|| {
                    WallClock::new(head.or(self.last_clock.map(|c| c.0)).unwrap_or(0), now)
                });
                Some(w.now(now))
            }
            None => None,
        };
        if self.mode != ClockMode::Bridge {
            self.bridge_from_jump = false;
        }
        // While bridging a refill (track switch), the sound should come back exactly at
        // the bridge's time. Not after a jump: that bridge starts at the newest picture,
        // near the live edge, where audio could never get ahead of it.
        audio.set_resume_pts(match (self.mode, clock) {
            (ClockMode::Bridge, Some(c)) if !self.bridge_from_jump => {
                Some(c + audio.clock.delay_us())
            }
            _ => None,
        });
        let Some(mut clock) = clock else {
            self.mode = ClockMode::Still;
            if !self.shown_any {
                let f = self.picker.take_first()?;
                self.shown_any = true;
                return Some(f);
            }
            return None;
        };
        // Back from a gap in the ticks (a minimized window): the queued pictures are from
        // before it and far behind the sound. Drop them as late; they are not a jump.
        if self.mode == ClockMode::Audio
            && let Some((left, at)) = self.last_clock
            && now.saturating_duration_since(at) > TICK_GAP
        {
            self.stale = Some((left - STALE_MARGIN, clock, now + STALE_FOR));
        }
        if let Some((lo, hi, until)) = self.stale {
            let n = self.picker.drop_between(lo, hi - slack_us);
            if n > 0 {
                log::debug!("dropped {n} pictures from while the window was hidden");
            }
            if now > until || self.picker.head_pts().is_some_and(|h| h >= hi - slack_us) {
                self.stale = None;
            }
        }
        // A jump in the timestamps (splice, loop): start over on the new timeline.
        if let Some(head) = self.picker.head_pts()
            && (head - clock).abs() > JUMP
        {
            self.resets += 1;
            log::info!(
                "timestamp jump of {:.1} s: resynchronising",
                (head - clock) as f64 / 1e6
            );
            match self.mode {
                ClockMode::Audio | ClockMode::Bridge => {
                    // Old-timeline audio is useless now; bridge on real time from the new
                    // picture until the ring has refilled with new audio.
                    audio.flush();
                    audio.set_resume_pts(None);
                    self.mode = ClockMode::Bridge;
                    self.bridge_from_jump = true;
                }
                _ => {
                    self.wall = Some(WallClock::new(head, now));
                }
            }
            clock = head;
        }
        self.last_clock = Some((clock, now));
        let f = self.picker.pick(clock, slack_us);
        if f.is_some() {
            self.shown_any = true;
        }
        f
    }

    /// Microseconds until the next frame is due (for `request_repaint_after`).
    pub fn next_due_in(&self) -> Option<i64> {
        let c = self.last_clock?.0;
        self.picker.next_due_in(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ColorSpace;

    fn pcm(pts_us: i64, ms: u32, value: f32) -> Pcm {
        let n = (48 * ms) as usize;
        Pcm {
            rate: 48_000,
            channels: 2,
            samples: vec![value; n * 2],
            pts_us: Some(pts_us),
        }
    }

    fn frame(pts_us: i64) -> Frame {
        Frame {
            width: 2,
            height: 2,
            y: vec![0; 4],
            uv: vec![0; 2],
            color: ColorSpace::Bt709,
            full_range: false,
            pts_us: Some(pts_us),
            sar: (1, 1),
            hw: false,
            deinterlaced: false,
        }
    }

    #[test]
    fn ring_fills_to_the_target_then_plays_with_timestamps() {
        let mut r = AudioRing::new();
        r.push(&pcm(1_000_000, 200, 0.5));
        let mut out = vec![1.0; 960];
        assert_eq!(r.pull(&mut out), None);
        assert!(out.iter().all(|&s| s == 0.0));
        r.push(&pcm(1_200_000, 250, 0.5));
        assert_eq!(r.pull(&mut out), Some(1_000_000));
        assert!(out.iter().all(|&s| s == 0.5));
        // 480 frames = 10 ms later.
        assert_eq!(r.pull(&mut out), Some(1_010_000));
    }

    #[test]
    fn a_backlog_right_after_the_start_is_trimmed_to_the_target() {
        let mut r = AudioRing::new();
        r.push(&pcm(0, 410, 0.1));
        let mut out = vec![0.0; 960];
        assert_eq!(r.pull(&mut out), Some(0));
        // The probe's backlog lands just after the start: cut to target + band at once.
        r.push(&pcm(410_000, 400, 0.1));
        let lvl = r.level();
        let high = AUDIO_TARGET + AUDIO_BAND;
        assert!(
            lvl >= high && lvl <= high + Duration::from_millis(1),
            "{lvl:?}"
        );
        // Later (after the startup window), the same excess is left to drift control.
        let mut later = AudioRing::new();
        let mut out = vec![0.0; 960];
        for i in 0..500 {
            later.push(&pcm(i * 10_000, 10, 0.1));
            later.pull(&mut out);
        }
        later.push(&pcm(5_000_000, 400, 0.1));
        assert!(later.level() > high, "{:?}", later.level());
    }

    #[test]
    fn paced_audio_keeps_the_beginning_of_a_burst() {
        let mut r = AudioRing::new();
        r.push_keeping(&pcm(5_000_000, 2_000, 0.25));
        assert!(r.level() >= Duration::from_millis(1_900));
        let mut out = vec![0.0; 960];
        // 2 s is already past the start threshold, so the first pull is the start.
        assert_eq!(r.pull(&mut out), Some(5_000_000));
        let out_live = AudioOut::new();
        assert!(out_live.has_room());
        out_live.push_keeping(&pcm(0, 600, 0.1));
        assert!(!out_live.has_room());
    }

    #[test]
    fn a_restart_resumes_at_the_bridge_time() {
        let mut r = AudioRing::new();
        r.push(&pcm(1_000_000, 400, 0.1));
        let mut out = vec![0.0; 960];
        // The bridge is 100 ms ahead of the new track's first sample: skip to it.
        assert_eq!(r.pull_from(&mut out, Some(1_100_000)), Some(1_100_000));
        // Once playing, the hint doesn't matter.
        assert_eq!(r.pull_from(&mut out, Some(9_000_000)), Some(1_110_000));
        // Too far ahead (the audio is really late): played as it is, not held off.
        let mut late = AudioRing::new();
        late.push(&pcm(1_000_000, 400, 0.1));
        assert_eq!(late.pull_from(&mut out, Some(2_000_000)), Some(1_000_000));
        // After the resume skip, less than REPRIME left: keep filling.
        let mut thin = AudioRing::new();
        thin.push(&pcm(1_000_000, 180, 0.1));
        assert_eq!(thin.pull_from(&mut out, Some(1_100_000)), None);
        thin.push(&pcm(1_180_000, 80, 0.1));
        assert_eq!(thin.pull_from(&mut out, Some(1_100_000)), Some(1_100_000));
    }

    #[test]
    fn a_mid_stream_underrun_reprimes_sooner_than_a_cold_start() {
        let mut r = AudioRing::new();
        let mut out = vec![0.0; 960];
        r.push(&pcm(0, 400, 0.1));
        assert!(r.pull(&mut out).is_some());
        // Drain everything: the ring goes back to filling.
        while r.playing() {
            r.pull(&mut out);
        }
        assert!(!r.playing());
        // Less than a cold-start fill, but enough to reprime.
        r.push(&pcm(5_000_000, 150, 0.1));
        assert_eq!(r.pull(&mut out), Some(5_000_000));
    }

    /// B1: the new track's audio is 150–450 ms behind the bridge clock, which keeps
    /// moving in real time while audio keeps arriving. Sound must come back.
    #[test]
    fn a_track_behind_the_bridge_still_comes_back() {
        for behind_ms in [150i64, 300, 450] {
            let mut r = AudioRing::new();
            let mut out = vec![0.0; 960]; // 10 ms per pull
            let mut audio_pts = 0i64;
            let mut bridge = behind_ms * 1000;
            let mut resumed = None;
            for step in 0..100 {
                // 10 ms of new audio arrives per 10 ms, like a live stream.
                r.push(&pcm(audio_pts, 10, 0.1));
                audio_pts += 10_000;
                if r.pull_from(&mut out, Some(bridge)).is_some() {
                    resumed = Some(step);
                    break;
                }
                bridge += 10_000;
            }
            let step = resumed.unwrap_or_else(|| panic!("{behind_ms} ms behind: never resumed"));
            assert!(
                step <= 25,
                "{behind_ms} ms behind: resumed after {step} pulls"
            );
        }
    }

    #[test]
    fn reset_and_flush_forget_the_resume_point() {
        let out = AudioOut::new();
        out.set_resume_pts(Some(5_000_000));
        out.flush();
        assert_eq!(out.resume_pts.load(Ordering::Relaxed), i64::MIN);
        out.set_resume_pts(Some(5_000_000));
        out.reset();
        assert_eq!(out.resume_pts.load(Ordering::Relaxed), i64::MIN);
    }

    #[test]
    fn ring_caps_after_a_stall() {
        let mut r = AudioRing::new();
        for i in 0..40 {
            r.push(&pcm(i * 32_000, 32, 0.1));
        }
        assert!(r.level() <= AUDIO_CAP);
        assert!(r.level() >= AUDIO_TARGET);
    }

    /// Feed audio at `ppm` faster/slower than the device pulls it for 10 simulated
    /// minutes: drift control keeps the level within target ± band.
    fn simulate_drift(ppm: f64) -> (Duration, Duration, u64, u64) {
        let mut r = AudioRing::new();
        let mut out = vec![0.0; 960]; // 10 ms per pull
        let src_rate = 48_000.0 * (1.0 + ppm / 1e6);
        let (mut produced, mut pts) = (0.0f64, 0i64);
        let (mut lo, mut hi) = (Duration::MAX, Duration::ZERO);
        for step in 0..60_000 {
            // Source: 32 ms AC-3 frames, as they come in.
            let want = (step as f64 + 1.0) * 0.010 * src_rate;
            while produced + 1536.0 <= want + 9600.0 {
                r.push(&pcm(pts, 32, 0.1));
                produced += 1536.0;
                pts += 32_000;
            }
            r.pull(&mut out);
            if step > 500 && r.playing() {
                lo = lo.min(r.level());
                hi = hi.max(r.level());
            }
        }
        (lo, hi, r.dropped, r.repeated)
    }

    #[test]
    fn drift_control_holds_the_level_in_band_for_10_minutes() {
        for ppm in [500.0, -500.0] {
            let (lo, hi, dropped, repeated) = simulate_drift(ppm);
            assert!(
                lo >= AUDIO_TARGET - AUDIO_BAND - Duration::from_millis(40)
                    && hi <= AUDIO_TARGET + AUDIO_BAND + Duration::from_millis(40),
                "{ppm} ppm: level {lo:?}..{hi:?} (dropped {dropped}, repeated {repeated})"
            );
            if ppm > 0.0 {
                assert!(dropped > 0);
            } else {
                assert!(repeated > 0);
            }
        }
    }

    #[test]
    fn audio_clock_interpolates_and_applies_latency() {
        let c = AudioClock::default();
        let t = Instant::now();
        assert_eq!(c.now(t), None);
        c.set_latency(Duration::from_millis(50));
        c.publish(Some(10_000_000), t);
        assert_eq!(c.now(t), Some(9_950_000));
        assert_eq!(c.now(t + Duration::from_millis(20)), Some(9_970_000));
        // Freewheels up to the default period (250 ms), then holds.
        assert_eq!(c.now(t + Duration::from_millis(250)), Some(10_200_000));
        assert_eq!(c.now(t + Duration::from_secs(1)), Some(10_200_000));
        c.set_offset_ms(100);
        assert_eq!(c.now(t), Some(9_850_000));
    }

    #[test]
    fn a_mid_stream_underrun_keeps_the_clock_freewheeling() {
        let out = AudioOut::new();
        out.clock.set_latency(Duration::ZERO);
        out.clock.set_period(Duration::from_millis(500));
        out.push(&pcm(1_000_000, 400, 0.1));
        let mut buf = vec![0.0; 960];
        let t = Instant::now();
        out.pull(&mut buf, t);
        assert!(out.playing());
        // Drain until the ring underruns.
        for i in 0..50 {
            out.pull(&mut buf, t + Duration::from_millis(10 * (i + 1)));
        }
        assert!(!out.playing());
        let during = out.clock.now(t + Duration::from_millis(600));
        assert!(during.is_some(), "clock must not clear on underrun");
        // Still advancing (freewheel refresh), not stuck at the underrun instant.
        let later = out.clock.now(t + Duration::from_millis(700));
        assert!(
            later.is_some_and(|p| p > during.unwrap()),
            "{during:?} -> {later:?}"
        );
    }

    #[test]
    fn hold_outputs_silence_and_does_not_republish_the_clock() {
        let out = AudioOut::new();
        out.clock.set_latency(Duration::ZERO);
        out.clock.set_period(Duration::from_millis(500));
        out.push(&pcm(1_000_000, 400, 0.1));
        let mut buf = vec![0.0; 960];
        let t = Instant::now();
        out.pull(&mut buf, t);
        out.set_hold(true);
        out.pull(&mut buf, t + Duration::from_secs(5));
        assert!(buf.iter().all(|s| *s == 0.0));
        // Still the publish from `t`, capped at the freewheel period — not a fresh one.
        let frozen = out.clock.now(t + Duration::from_secs(5));
        let capped = out.clock.now(t + Duration::from_millis(500));
        assert_eq!(frozen, capped);
    }

    #[test]
    fn picker_shows_the_newest_due_frame_and_drops_late_ones() {
        // 59.94 fps
        let d = 16_683;
        let mut p = FramePicker::default();
        for i in 0..6 {
            p.push(frame(i * d));
        }
        assert!(p.pick(-20_000, 8_000).is_none());
        assert_eq!(p.pick(0, 8_000).unwrap().pts_us, Some(0));
        // Three frames late: the newest due is shown, two dropped.
        assert_eq!(p.pick(3 * d, 8_000).unwrap().pts_us, Some(3 * d));
        assert_eq!((p.presented, p.dropped), (2, 2));
        assert_eq!(p.next_due_in(3 * d), Some(d));
        // 29.97 fps, clock between frames: the earlier one stays up.
        let mut q = FramePicker::default();
        q.push(frame(0));
        q.push(frame(33_367));
        assert_eq!(q.pick(20_000, 8_000).unwrap().pts_us, Some(0));
        assert!(q.pick(25_000, 8_000).is_none());
    }

    #[test]
    fn presenter_still_then_audio_then_wall_fallback() {
        let audio = AudioOut::new();
        let t = Instant::now();
        let mut p = Presenter::new();
        p.push(frame(5_000_000), t);
        p.push(frame(5_016_683), t);
        // No clock yet: the first picture as a still, once.
        assert_eq!(p.tick(&audio, t, 8_000).unwrap().pts_us, Some(5_000_000));
        assert!(p.tick(&audio, t, 8_000).is_none());
        assert_eq!(p.mode(), ClockMode::Still);
        // No audio for 1.5 s: wall clock from the next frame, "no sound".
        let later = t + AUDIO_WAIT;
        assert_eq!(
            p.tick(&audio, later, 8_000).unwrap().pts_us,
            Some(5_016_683)
        );
        assert!(p.no_sound());
    }

    #[test]
    fn presenter_follows_audio_and_resets_on_a_jump() {
        let audio = AudioOut::new();
        let t = Instant::now();
        let mut p = Presenter::new();
        audio.push(&pcm(1_000_000, 450, 0.1));
        let mut out = vec![0.0; 960];
        audio.pull(&mut out, t);
        for i in 0..4 {
            p.push(frame(1_000_000 + i * 16_683), t);
        }
        assert_eq!(p.tick(&audio, t, 8_000).unwrap().pts_us, Some(1_000_000));
        assert_eq!(p.mode(), ClockMode::Audio);
        // New frames 30 s earlier (a splice): reset, audio flushed, bridge on real time.
        p.picker.clear();
        p.push(frame(-29_000_000), t);
        p.push(frame(-28_983_317), t);
        let f = p.tick(&audio, t + Duration::from_millis(5), 8_000).unwrap();
        assert_eq!(f.pts_us, Some(-29_000_000));
        assert_eq!(p.resets, 1);
        assert_eq!(p.mode(), ClockMode::Bridge);
        assert!(!audio.playing());
        // The bridge keeps time: the next frame comes 16.7 ms later.
        assert!(
            p.tick(&audio, t + Duration::from_millis(10), 8_000)
                .is_none()
        );
        assert!(
            p.tick(&audio, t + Duration::from_millis(24), 8_000)
                .is_some()
        );
        assert_eq!(p.resets, 1);
    }
}
