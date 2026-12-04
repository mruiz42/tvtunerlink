//! The tune controller: turns "play this channel" into a stream, a player and pictures
//! on screen, and draws the video area with its on-screen messages.
//!
//! - **Cancel before tune**: the old stream's socket is shut down synchronously before
//!   the new request goes out, so the tuner is free for it (the tuner stays allocated
//!   until the client closes TCP).
//! - **ch± is debounced** (400 ms): holding ↑ moves the banner through channels; only the
//!   one it lands on is tuned, so a tuner isn't taken and dropped five times.
//! - The tuner's answer can take ~10 s (no signal), so the request runs on a thread; a
//!   channel change during it cancels it.
//! - While tuning, the last picture stays, dimmed, with "Tuning…"; the first decoded
//!   picture shows at once, and clocked playback starts when the audio is ready.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Rect, pos2, vec2};
use eframe::egui_wgpu;

use device::{
    CancelToken, Channel, Device, FileIndex, RingOpts, SharedRing, StreamOpts, TuneError,
    TunerStatus, TunerStream,
};
use video::player::ReadSeek;
use video::{
    AudioOut, Codec, Frame, HwMode, Player, PlayerEvent, PlayerOpts, Presenter, StopReason, Track,
};

use crate::ingest::Ingest;

use crate::audio::Audio;
use crate::jobs::Job;
use crate::render::{FULL_VIEW, VideoCallback};
use crate::state::{Input, Phase, Problem, STILL_TUNING, TuneState};

/// ch± settles this long before tuning.
pub const DEBOUNCE: Duration = Duration::from_millis(400);
/// The channel banner shows this long after a change.
const BANNER: Duration = Duration::from_secs(4);
const VIDEO_ID: u64 = 0;

/// How far ←/→ and the ±10 buttons move in a recording.
const FILE_STEP: Duration = Duration::from_secs(10);

/// A recording playing from disk: where it is, and how to seek in it.
struct FileSeek {
    rec_id: u64,
    path: PathBuf,
    /// Keyframes by time. `None` while the recording is still being indexed.
    index: Option<Arc<FileIndex>>,
    /// Where the last seek landed. Shown until the new pictures carry a clock.
    pending: Option<Duration>,
    /// Last known position into the recording.
    at: Duration,
    /// The key playback started or last seeked from: the picture clock is measured
    /// against it (see [`FileIndex::position`]).
    anchor: usize,
    /// The player read to the end of the file.
    ended: bool,
}

/// One tuned channel, or a recording playing from disk.
struct Session {
    channel: Channel,
    token: CancelToken,
    opening: Option<Receiver<Result<TunerStream, TuneError>>>,
    player: Option<Player>,
    /// Rewind buffer. None for a file, or when the disk couldn't take one.
    ring: Option<SharedRing>,
    /// The thread reading the tuner. Taken out when a recording keeps the socket.
    ingest: Option<Ingest>,
    /// The recording kept the tuner; don't cancel it from here.
    handed_off: bool,
    /// File playback: block the reader while paused, and end it on stop.
    file_hold: Option<Arc<AtomicBool>>,
    file_stop: Option<Arc<AtomicBool>>,
    file: Option<FileSeek>,
    codec: Option<Codec>,
    hw: Option<&'static str>,
    tracks: Vec<Track>,
    track: Option<usize>,
    audio_codec: Option<String>,
}

impl Session {
    /// Stop the player first, then either hand the tuner to a recording or free it.
    fn retire(&mut self, adopted: &mut Vec<Ingest>) {
        if let Some(p) = &self.player {
            p.stop();
        }
        if let Some(stop) = &self.file_stop {
            stop.store(true, Ordering::SeqCst);
        }
        let keep = self.ingest.as_ref().is_some_and(|i| i.tee_active());
        if keep && let Some(ing) = self.ingest.take() {
            ing.file_only();
            adopted.push(ing);
            self.handed_off = true;
        }
        if !self.handed_off {
            self.token.cancel();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(stop) = &self.file_stop {
            stop.store(true, Ordering::SeqCst);
        }
        if !self.handed_off {
            self.token.cancel();
        }
        if let Some(p) = &self.player {
            p.stop();
        }
    }
}

/// Pause / seek state for the control bar.
pub struct Transport {
    pub paused: bool,
    pub can_seek: bool,
    pub at_live: bool,
    pub behind: Duration,
    /// How much of the rewind buffer is stored. Zero for a recording file.
    pub buffered: Duration,
    pub full: bool,
    pub disk_low: bool,
    pub is_file: bool,
    /// A recording: how far into it, and how long it is (once indexed).
    pub position: Duration,
    pub length: Option<Duration>,
    /// A recording that played to its end.
    pub ended: bool,
}

pub struct PlaybackOpts {
    pub hw: HwMode,
    pub deinterlace: bool,
    pub language: Option<String>,
    pub forced_track: Option<usize>,
    /// Open the sound device (false in tests: no audio hardware needed).
    pub sound: bool,
}

pub struct Playback {
    out: Arc<AudioOut>,
    pub audio: Audio,
    session: Option<Session>,
    /// For the tuner list shown with "all tuners are in use".
    device: Option<Device>,
    tuners: Option<Job<Result<Vec<TunerStatus>, device::Error>>>,
    busy_with: Vec<String>,
    /// Recordings that kept a tuner after the viewer left that channel.
    adopted: Vec<Ingest>,
    /// The tuner said the channel is gone: the app should reload the lineup.
    reload_lineup: bool,
    pending: Option<(Channel, Instant)>,
    state: TuneState,
    presenter: Presenter,
    /// The picture on the GPU (for its size and aspect), and one to upload this paint.
    shown: Option<Arc<Frame>>,
    upload: Option<Arc<Frame>>,
    banner_until: Option<Instant>,
    pub opts: PlaybackOpts,
    /// Physical-pixel rect of the picture last drawn (screenshot checks).
    pub video_rect: Option<Rect>,
    stats: Stats,
}

/// How smooth playback is, logged every [`STATS_EVERY`] while a stream plays: at debug
/// level, or at info with `TVTUNERLINK_STATS=1` (to send from a machine that stutters).
#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    last_tick: Option<Instant>,
    /// Time between `update` calls, µs.
    ticks: Vec<u32>,
    /// presented, dropped, discarded, underruns at `since`.
    base: [u64; 4],
}

const STATS_EVERY: Duration = Duration::from_secs(10);

impl Stats {
    fn tick(&mut self, now: Instant, counts: [u64; 4]) {
        if let Some(last) = self.last_tick {
            self.ticks.push(
                now.saturating_duration_since(last)
                    .as_micros()
                    .min(u32::MAX as u128) as u32,
            );
        }
        self.last_tick = Some(now);
        // A new channel restarts the counters.
        if counts.iter().zip(self.base).any(|(c, b)| *c < b) {
            self.base = [0; 4];
        }
        let since = *self.since.get_or_insert(now);
        if now.saturating_duration_since(since) < STATS_EVERY {
            return;
        }
        let d: Vec<u64> = counts.iter().zip(self.base).map(|(c, b)| c - b).collect();
        self.ticks.sort_unstable();
        let pick = |q: f64| {
            let i = ((self.ticks.len() as f64 - 1.0) * q).round().max(0.0) as usize;
            self.ticks.get(i).copied().unwrap_or(0) as f64 / 1000.0
        };
        let line = format!(
            "playback: ui frame p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms; pictures shown {}, \
             late {}, skipped by decoder {}; sound ran dry {} times",
            pick(0.5),
            pick(0.95),
            pick(1.0),
            d[0],
            d[1],
            d[2],
            d[3]
        );
        if std::env::var_os("TVTUNERLINK_STATS").is_some() {
            log::info!("{line}");
        } else {
            log::debug!("{line}");
        }
        self.ticks.clear();
        self.since = Some(now);
        self.base = counts;
    }

    /// Nothing playing: the next stream starts a fresh period.
    fn idle(&mut self) {
        self.since = None;
        self.last_tick = None;
        self.ticks.clear();
    }
}

impl Playback {
    pub fn new(opts: PlaybackOpts, now: Instant) -> Self {
        let out = Arc::new(AudioOut::new());
        Self {
            audio: Audio::new(out.clone()),
            out,
            session: None,
            pending: None,
            state: TuneState::new(now),
            presenter: Presenter::new(),
            shown: None,
            upload: None,
            banner_until: None,
            device: None,
            tuners: None,
            busy_with: Vec::new(),
            adopted: Vec::new(),
            reload_lineup: false,
            opts,
            video_rect: None,
            stats: Stats::default(),
        }
    }

    /// The channel tuned (or about to be).
    pub fn channel(&self) -> Option<&Channel> {
        self.pending
            .as_ref()
            .map(|(c, _)| c)
            .or(self.session.as_ref().map(|s| &s.channel))
    }

    /// A debounced ch± tune is waiting.
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn is_active(&self) -> bool {
        self.session.is_some() || self.pending.is_some()
    }

    /// The tuner, for status lookups (None: not connected).
    pub fn set_device(&mut self, d: Option<Device>) {
        self.device = d;
    }

    /// True once after the tuner said the channel isn't in its lineup any more.
    pub fn take_lineup_reload(&mut self) -> bool {
        std::mem::take(&mut self.reload_lineup)
    }

    /// Tune now (list click, Enter, a typed number).
    pub fn tune(&mut self, ctx: &egui::Context, c: &Channel, now: Instant) {
        self.pending = None;
        self.start(ctx, c.clone(), now, Input::Tune);
    }

    /// Try the current channel again (the Retry button, or a due automatic retry).
    pub fn retry(&mut self, ctx: &egui::Context, now: Instant) {
        if let Some(c) = self.session.as_ref().map(|s| s.channel.clone()) {
            self.start(ctx, c, now, Input::Retry);
        }
    }

    /// Tune after the debounce (ch±); a newer call replaces this one.
    pub fn tune_soon(&mut self, c: &Channel, now: Instant) {
        self.pending = Some((c.clone(), now + DEBOUNCE));
        self.banner_until = Some(now + BANNER);
    }

    pub fn stop(&mut self, now: Instant) {
        self.pending = None;
        if let Some(mut session) = self.session.take() {
            session.retire(&mut self.adopted);
        }
        self.out.set_hold(false);
        self.out.reset();
        self.presenter = Presenter::new();
        self.shown = None;
        self.state.on(Input::Stop, now);
    }

    /// Recordings still holding a tuner after the viewer changed channel.
    pub fn adopted_count(&self) -> u32 {
        self.adopted.iter().filter(|i| !i.finished()).count() as u32
    }

    /// The ingest of the channel on screen, when a recording can share it.
    pub fn share_tee(&self) -> Option<Arc<std::sync::Mutex<Option<crate::ingest::TeeFile>>>> {
        self.session
            .as_ref()
            .and_then(|s| s.ingest.as_ref().map(|i| Arc::clone(&i.tee)))
    }

    /// Live channel actually streaming (not a file, not merely highlighted).
    pub fn live_channel(&self) -> Option<&Channel> {
        let s = self.session.as_ref()?;
        if s.file_hold.is_some() {
            return None;
        }
        Some(&s.channel)
    }

    pub fn transport(&self) -> Option<Transport> {
        let s = self.session.as_ref()?;
        if s.file_hold.is_some() {
            let f = s.file.as_ref();
            let length = f.and_then(|f| f.index.as_ref()).map(|ix| ix.duration());
            return Some(Transport {
                paused: s
                    .file_hold
                    .as_ref()
                    .is_some_and(|h| h.load(Ordering::Relaxed)),
                can_seek: length.is_some_and(|l| !l.is_zero()),
                at_live: false,
                behind: Duration::ZERO,
                buffered: Duration::ZERO,
                full: false,
                disk_low: false,
                is_file: true,
                position: f.map(|f| f.pending.unwrap_or(f.at)).unwrap_or_default(),
                length,
                ended: f.is_some_and(|f| f.ended),
            });
        }
        let ring = s.ring.as_ref()?;
        let st = ring.status();
        Some(Transport {
            paused: st.paused,
            can_seek: true,
            at_live: st.at_live,
            behind: st.behind,
            buffered: st.buffered,
            full: st.full,
            disk_low: st.disk_low,
            is_file: false,
            position: Duration::ZERO,
            length: None,
            ended: false,
        })
    }

    /// Pause or resume. False when there's nothing that can pause (no rewind buffer).
    pub fn toggle_pause(&mut self) -> bool {
        let Some(s) = self.session.as_ref() else {
            return false;
        };
        if s.file.as_ref().is_some_and(|f| f.ended) {
            return self.seek_to(Duration::ZERO);
        }
        if let Some(hold) = s.file_hold.clone() {
            let on = !hold.load(Ordering::Relaxed);
            hold.store(on, Ordering::Relaxed);
            self.out.set_hold(on);
            return true;
        }
        let Some(ring) = s.ring.clone() else {
            return false;
        };
        let on = !ring.paused();
        ring.set_paused(on);
        self.out.set_hold(on);
        true
    }

    /// Step the rewind buffer by one segment. False when it isn't a live buffer.
    pub fn seek_step(&mut self, delta: i32) -> bool {
        if let Some(f) = self.session.as_ref().and_then(|s| s.file.as_ref()) {
            let at = f.pending.unwrap_or(f.at);
            let to = if delta < 0 {
                at.saturating_sub(FILE_STEP * delta.unsigned_abs())
            } else {
                at + FILE_STEP * delta.unsigned_abs()
            };
            return self.seek_to(to);
        }
        let Some(ring) = self.session.as_ref().and_then(|s| s.ring.clone()) else {
            return false;
        };
        let Some(pos) = ring.seek_by(delta) else {
            return false;
        };
        self.seek_player(pos);
        true
    }

    /// Seek to `behind` before the live edge. False when it isn't a live buffer
    /// or the playhead is already there.
    pub fn seek_behind(&mut self, behind: Duration) -> bool {
        let Some(ring) = self.session.as_ref().and_then(|s| s.ring.clone()) else {
            return false;
        };
        let Some(pos) = ring.seek_behind(behind) else {
            return false;
        };
        self.seek_player(pos);
        true
    }

    pub fn jump_live(&mut self) -> bool {
        let Some(ring) = self.session.as_ref().and_then(|s| s.ring.clone()) else {
            return false;
        };
        self.out.set_hold(false);
        if let Some(pos) = ring.jump_live() {
            self.seek_player(pos);
        }
        true
    }

    /// Move the running player. The decoder stays up; a fresh presenter forgets the
    /// pictures from before the seek so they are not treated as a timestamp jump.
    fn seek_player(&mut self, pos: u64) {
        // Drop the timeline we're leaving before the new presenter reads the clock.
        // Otherwise Live keeps the rewind clock and the new pictures wait on it.
        self.out.flush();
        if let Some(player) = self.session.as_ref().and_then(|s| s.player.as_ref()) {
            player.request_seek(pos);
            while player.frames.try_recv().is_ok() {}
        }
        // A fresh presenter forgets the queued pictures so they are not a timestamp
        // jump. The picture already on screen stays until the new one is ready.
        self.presenter = Presenter::new();
        self.upload = None;
    }

    /// Jump to `at` into the recording, on the keyframe at or before it. Resumes a
    /// paused recording (its reader is parked and wouldn't take the seek), and
    /// restarts one that ended. False when it isn't an indexed recording.
    pub fn seek_to(&mut self, at: Duration) -> bool {
        let Some(s) = self.session.as_ref() else {
            return false;
        };
        let Some(f) = s.file.as_ref() else {
            return false;
        };
        let Some(ix) = f.index.clone() else {
            return false;
        };
        let at = at.min(ix.duration());
        if f.ended {
            let (path, title, id) = (f.path.clone(), s.channel.guide_name.clone(), f.rec_id);
            return self
                .play_file(&path, &title, id, at, Some(ix), Instant::now())
                .is_ok();
        }
        let Some(key) = ix.key_at(at) else {
            return false;
        };
        if let Some(hold) = &s.file_hold {
            hold.store(false, Ordering::Relaxed);
            self.out.set_hold(false);
        }
        log::info!(
            "recording seek to {:.1}s: key at byte {} ({:.1}s)",
            at.as_secs_f32(),
            key.offset,
            ix.time_at(key.offset).as_secs_f32()
        );
        if let Some(f) = self.session.as_mut().and_then(|s| s.file.as_mut()) {
            let landed = ix.time_at(key.offset);
            f.pending = Some(landed);
            f.at = landed;
            f.anchor = ix.key_index_at(at).unwrap_or(0);
        }
        self.seek_player(key.offset);
        true
    }

    /// The recording playing: its id, where it is, and whether it reached the end.
    pub fn file_progress(&self) -> Option<(u64, Duration, bool)> {
        let f = self.session.as_ref()?.file.as_ref()?;
        Some((f.rec_id, f.pending.unwrap_or(f.at), f.ended))
    }

    /// Give the recording playing its index once it's built, so it can seek.
    pub fn attach_index(&mut self, rec_id: u64, ix: Arc<FileIndex>) {
        if let Some(f) = self.session.as_mut().and_then(|s| s.file.as_mut())
            && f.rec_id == rec_id
            && f.index.is_none()
        {
            f.index = Some(ix);
        }
    }

    /// Recording `rec_id` without its index yet.
    pub fn file_needs_index(&self) -> Option<u64> {
        let f = self.session.as_ref()?.file.as_ref()?;
        f.index.is_none().then_some(f.rec_id)
    }

    /// Play a finished recording through the same demuxer, from `at` when there is an
    /// index to find it in. Pause and seeking work like the rewind buffer.
    pub fn play_file(
        &mut self,
        path: &Path,
        title: &str,
        rec_id: u64,
        at: Duration,
        index: Option<Arc<FileIndex>>,
        now: Instant,
    ) -> io::Result<()> {
        self.stop(now);
        let mut file = std::fs::File::open(path)?;
        let mut start = Duration::ZERO;
        let mut anchor = 0;
        if let Some(ix) = &index
            && !at.is_zero()
            && let Some(i) = ix.key_index_at(at)
        {
            let key = ix.keys()[i];
            file.seek(SeekFrom::Start(key.offset))?;
            start = ix.time_at(key.offset);
            anchor = i;
        }
        let hold = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (hold2, stop2) = (Arc::clone(&hold), Arc::clone(&stop));
        // Same paced path as rewind: a file can be read faster than realtime, and the
        // live audio ring would skip ahead through it.
        let player = Player::start_shift(
            move |_io| {
                Ok(Box::new(HoldRead {
                    inner: file,
                    hold: hold2,
                    stop: stop2,
                }) as Box<dyn ReadSeek>)
            },
            Arc::new(AtomicBool::new(false)),
            self.out.clone(),
            self.player_opts(),
        );
        self.state.on(Input::Tune, now);
        self.state.on(Input::Answered, now);
        self.session = Some(Session {
            channel: Channel {
                guide_number: "Rec".into(),
                guide_name: title.to_string(),
                url: path.display().to_string(),
                ..Channel::default()
            },
            token: CancelToken::new(),
            opening: None,
            player: Some(player),
            ring: None,
            ingest: None,
            handed_off: false,
            file_hold: Some(hold),
            file_stop: Some(stop),
            file: Some(FileSeek {
                rec_id,
                path: path.to_path_buf(),
                index,
                pending: Some(start),
                at: start,
                anchor,
                ended: false,
            }),
            codec: None,
            hw: None,
            tracks: Vec::new(),
            track: None,
            audio_codec: None,
        });
        Ok(())
    }

    fn player_opts(&self) -> PlayerOpts {
        PlayerOpts {
            hw: self.opts.hw,
            deinterlace: self.opts.deinterlace,
            language: self.opts.language.clone(),
            track: self.opts.forced_track,
        }
    }

    fn start(&mut self, ctx: &egui::Context, c: Channel, now: Instant, how: Input) {
        // Old stream first: shut its socket so the tuner is free for the new request.
        if let Some(mut old) = self.session.take() {
            old.retire(&mut self.adopted);
        }
        self.out.reset();
        self.presenter = Presenter::new();
        if self.opts.sound {
            self.audio.ensure_started();
        }
        let retry = matches!(how, Input::Retry);
        if !retry {
            self.banner_until = Some(now + BANNER);
        }
        self.busy_with.clear();
        self.state.on(how, now);
        log::info!(
            "{} {} {}",
            if retry { "retrying" } else { "tuning" },
            c.guide_number,
            c.guide_name
        );
        let token = CancelToken::new();
        let (tx, rx) = channel();
        let (url, tok, ctx2) = (c.url.clone(), token.clone(), ctx.clone());
        let _ = std::thread::Builder::new()
            .name("tv-open".into())
            .spawn(move || {
                let _ = tx.send(TunerStream::open(&url, &StreamOpts::default(), &tok));
                ctx2.request_repaint();
            });
        self.session = Some(Session {
            channel: c,
            token,
            opening: Some(rx),
            player: None,
            ring: None,
            ingest: None,
            handed_off: false,
            file_hold: None,
            file_stop: None,
            file: None,
            codec: None,
            hw: None,
            tracks: Vec::new(),
            track: None,
            audio_codec: None,
        });
    }

    /// Switch the audio track of the playing channel (index into [`Self::tracks`]).
    /// Returns the track's language, to remember as the preference.
    pub fn set_track(&mut self, i: usize) -> Option<String> {
        let s = self.session.as_mut()?;
        let p = s.player.as_ref()?;
        let t = s.tracks.get(i)?;
        p.set_track(i);
        s.track = Some(i);
        t.language.clone()
    }

    /// The audio tracks and the one playing.
    pub fn tracks(&self) -> (&[Track], Option<usize>) {
        match &self.session {
            Some(s) => (&s.tracks, s.track),
            None => (&[], None),
        }
    }

    /// Audio delay setting, ms (positive: the picture waits for the sound).
    pub fn set_audio_delay(&self, ms: i32) {
        self.out.clock.set_offset_ms(ms);
    }

    /// Poll everything; call once per frame. Returns events worth noting by the app
    /// (the chosen track's language, for the preference).
    pub fn update(&mut self, ctx: &egui::Context, now: Instant) {
        if let Some((c, at)) = self.pending.take() {
            if now >= at {
                self.start(ctx, c, now, Input::Tune);
            } else {
                ctx.request_repaint_after(at - now);
                self.pending = Some((c, at));
            }
        }
        self.adopted.retain(|i| !i.finished());
        if self.state.due(now) {
            self.retry(ctx, now);
        }
        if let Some(j) = &self.tuners
            && let Some(r) = j.poll()
        {
            self.tuners = None;
            if let Ok(list) = r {
                self.busy_with = list
                    .iter()
                    .filter_map(|t| t.what().map(|w| format!("{}: {w}", t.resource)))
                    .collect();
            }
        }
        if matches!(self.state.phase(), Phase::Failed { .. }) {
            // Keep the countdown moving.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let Some(s) = &mut self.session else {
            self.stats.idle();
            return;
        };
        // The tuner's answer.
        if let Some(rx) = &s.opening {
            match rx.try_recv() {
                Ok(Ok(stream)) => {
                    s.opening = None;
                    log::info!("tuner {} streaming", stream.resource().unwrap_or("?"));
                    self.state.on(Input::Answered, now);
                    // Field access, not `&self`: `s` already borrows `session`.
                    let opts = PlayerOpts {
                        hw: self.opts.hw,
                        deinterlace: self.opts.deinterlace,
                        language: self.opts.language.clone(),
                        track: self.opts.forced_track,
                    };
                    let token = s.token.clone();
                    match SharedRing::open(shift_dir(), RingOpts::standard()) {
                        Ok(ring) => {
                            let ingest = Ingest::start(stream, ring.clone(), token);
                            let paused = ring.paused_flag();
                            let for_read = ring.clone();
                            s.player = Some(Player::start_shift(
                                move |io| {
                                    let mut reader = for_read.reader(io.cancel);
                                    reader.watch_seek(io.wake, io.armed);
                                    Ok(Box::new(reader) as Box<dyn ReadSeek>)
                                },
                                paused,
                                self.out.clone(),
                                opts,
                            ));
                            s.ring = Some(ring);
                            s.ingest = Some(ingest);
                        }
                        Err(e) => {
                            // Live TV still works; pause and rewind need the disk.
                            log::warn!("no rewind buffer ({e}); playing live only");
                            s.player = Some(Player::start(stream, self.out.clone(), opts));
                        }
                    }
                }
                Ok(Err(e)) => {
                    s.opening = None;
                    if e != TuneError::Cancelled {
                        log::warn!("{} refused: {e}", s.channel.guide_number);
                        match e {
                            TuneError::AllTunersBusy | TuneError::TunerInUse => {
                                // Say what the tuners are busy with.
                                if let Some(d) = self.device.clone() {
                                    self.tuners = Some(Job::spawn(ctx, move || d.status()));
                                }
                            }
                            TuneError::UnknownChannel => self.reload_lineup = true,
                            _ => {}
                        }
                        self.state.on(Input::Refused(e), now);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => s.opening = None,
            }
        }
        let Some(player) = &s.player else {
            self.stats.idle();
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        };
        while let Ok(e) = player.events.try_recv() {
            match e {
                PlayerEvent::Opened {
                    codec,
                    tracks,
                    track,
                } => {
                    s.codec = Some(codec);
                    s.tracks = tracks;
                    s.track = track;
                }
                PlayerEvent::Decoder { hw } => s.hw = hw,
                PlayerEvent::FirstFrame { .. } => {}
                PlayerEvent::Audio(a) => s.audio_codec = a,
                PlayerEvent::Tracks { tracks, track } => {
                    s.tracks = tracks;
                    s.track = track;
                }
                PlayerEvent::Stopped(StopReason::Ended) if s.file.is_some() => {
                    // The end of a recording: keep the last picture, say Finished.
                    if let Some(f) = s.file.as_mut() {
                        f.ended = true;
                        f.pending = None;
                        if let Some(ix) = &f.index {
                            f.at = ix.duration();
                        }
                    }
                }
                PlayerEvent::Stopped(r) => {
                    log::warn!("playback of {} stopped: {r:?}", s.channel.guide_number);
                    match r {
                        StopReason::Failed(m) => self.state.on(Input::Unplayable(m), now),
                        StopReason::Ended | StopReason::Lost(_) => self.state.on(Input::Lost, now),
                    }
                }
            }
        }
        while !self.presenter.picker.is_full() {
            match player.frames.try_recv() {
                Ok(f) => self.presenter.push(f, now),
                Err(_) => break,
            }
        }
        self.stats.tick(
            now,
            [
                self.presenter.picker.presented,
                self.presenter.picker.dropped,
                player.frames_discarded(),
                self.out.underruns(),
            ],
        );
        if let Some(f) = self.presenter.tick(&self.out, now, 8_000) {
            if self.state.phase() == &Phase::Starting {
                self.state.on(Input::FirstFrame, now);
            }
            let f = Arc::new(f);
            self.upload = Some(f.clone());
            self.shown = Some(f);
        }
        // A recording's position is the picture clock against its first keyframe.
        // After a seek the fresh presenter has no clock until the new pictures come,
        // and the seek target stands in until then.
        if let Some(clock) = self.presenter.clock()
            && let Some(f) = self.session.as_mut().and_then(|s| s.file.as_mut())
            && !f.ended
            && let Some(ix) = &f.index
            && let Some(at) = ix.position(&mut f.anchor, clock)
        {
            f.at = at;
            f.pending = None;
        }
        // Repaint at display rate while a stream runs (frames are due every 16–33 ms).
        ctx.request_repaint();
    }

    /// State name for the screenshot JSON.
    pub fn state_name(&self, now: Instant) -> &'static str {
        if self.pending.is_some() {
            return "tuning";
        }
        self.state.name(now)
    }

    /// Fields for the screenshot JSON.
    pub fn shot_fields(&self, now: Instant) -> serde_json::Value {
        let s = self.session.as_ref();
        let track = s.and_then(|s| s.track.and_then(|t| s.tracks.get(t)));
        serde_json::json!({
            "state": self.state_name(now),
            "channel": self.channel().map(|c| c.guide_number.clone()),
            "frames_presented": self.presenter.picker.presented,
            "frames_dropped": self.presenter.picker.dropped,
            "deinterlaced": self.shown.as_ref().map(|f| f.deinterlaced),
            "codec": s.and_then(|s| s.codec).map(|c| c.name()),
            "hw": s.and_then(|s| s.hw),
            "track": s.and_then(|s| s.track).zip(track).map(|(i, t)| track_label(t, i)),
            "tracks": s.map(|s| s.tracks.len()),
            "no_sound": self.presenter.no_sound(),
            "clock": format!("{:?}", self.presenter.mode()),
            "video_rect": self.video_rect.map(|r| [r.min.x, r.min.y, r.width(), r.height()]),
        })
    }

    /// Draw the video area: picture (letterboxed by its display aspect) plus messages.
    pub fn ui(&mut self, ui: &mut egui::Ui, now: Instant) {
        let area = ui.max_rect();
        ui.painter().rect_filled(area, 0.0, Color32::BLACK);
        self.video_rect = None;
        if let Some(f) = self.shown.clone() {
            let r = fit(area, f.display_aspect());
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(
                r,
                VideoCallback {
                    tile: VIDEO_ID,
                    new_frame: self.upload.take(),
                    view: FULL_VIEW,
                },
            ));
            let ppp = ui.ctx().pixels_per_point();
            self.video_rect = Some(Rect::from_min_size(
                (r.min.to_vec2() * ppp).to_pos2(),
                r.size() * ppp,
            ));
            if !matches!(self.state.phase(), Phase::Playing) {
                // Tuning, or failed: the last picture stays, dimmed.
                ui.painter()
                    .rect_filled(r, 0.0, Color32::from_black_alpha(170));
            }
        }
        self.messages(ui, area, now);
    }

    fn messages(&mut self, ui: &mut egui::Ui, area: Rect, now: Instant) {
        let Some(c) = self.channel().cloned() else {
            return;
        };
        // Banner: number, name, tags; top-left, for a few seconds after a change.
        if self.banner_until.is_some_and(|t| now < t) {
            let text = format!("{}  {}", c.guide_number, c.guide_name);
            draw_box(ui, area.left_top() + vec2(20.0, 20.0), &text, 24.0, false);
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        let center = |msg: &str, size: f32| {
            let g = ui.painter().layout_no_wrap(
                msg.to_string(),
                egui::FontId::proportional(size),
                Color32::WHITE,
            );
            pos2(
                area.center().x - g.size().x / 2.0,
                area.center().y - g.size().y / 2.0,
            )
        };
        let label = format!("{} {}", c.guide_number, c.guide_name);
        let msg: Option<String> = if self.pending.is_some() {
            Some(label.clone())
        } else {
            match self.state.phase() {
                Phase::Tuning
                    if now.saturating_duration_since(self.state.since()) >= STILL_TUNING =>
                {
                    Some("Still tuning, waiting for a signal…".into())
                }
                Phase::Tuning | Phase::Starting => Some(format!("Tuning {label}…")),
                Phase::Failed { problem, .. } => {
                    let mut m = problem_text(problem, &label);
                    if !self.busy_with.is_empty() {
                        m.push('\n');
                        m.push_str(&self.busy_with.join("\n"));
                    }
                    match self.state.retry_in(now) {
                        Some(secs) => m.push_str(&format!("\nTrying again in {secs} s")),
                        None if self.state.attempt() > 1
                            && problem == &Problem::Tune(TuneError::StreamLost) =>
                        {
                            m.push_str("\nStill no stream after several tries.")
                        }
                        None => {}
                    }
                    Some(m)
                }
                _ => None,
            }
        };
        if let Some(m) = msg {
            let at = center(&m, 20.0);
            let bottom = draw_box(ui, at, &m, 20.0, false);
            if matches!(self.state.phase(), Phase::Failed { .. }) && retryable(self.state.phase()) {
                let r =
                    Rect::from_center_size(pos2(area.center().x, bottom + 30.0), vec2(110.0, 30.0));
                if ui.put(r, egui::Button::new("Retry now")).clicked() {
                    self.retry(&ui.ctx().clone(), now);
                }
            }
        }
        if self.presenter.no_sound() && matches!(self.state.phase(), Phase::Playing) {
            draw_box(
                ui,
                area.right_top() + vec2(-120.0, 20.0),
                "No sound",
                14.0,
                true,
            );
        }
    }
}

/// Whether a "Retry now" button makes sense (not for copy protection or a channel that
/// is gone).
fn retryable(p: &Phase) -> bool {
    !matches!(
        p,
        Phase::Failed {
            problem: Problem::Tune(TuneError::ContentProtected | TuneError::UnknownChannel),
            ..
        }
    )
}

/// UI text for a problem.
pub fn problem_text(p: &Problem, label: &str) -> String {
    match p {
        Problem::Tune(TuneError::AllTunersBusy) => "Both tuners are in use".into(),
        Problem::Tune(TuneError::NoSignal) => {
            format!("No signal on {label}. Check the antenna, or try another channel.")
        }
        Problem::Tune(TuneError::StreamLost) => format!("The stream of {label} was lost"),
        Problem::Tune(TuneError::Unreachable(e)) => format!("Can't reach the tuner ({e})"),
        Problem::Tune(e) => e.to_string(),
        Problem::Player(m) => format!("Can't play {label}: {m}"),
    }
}

/// A track's label: "English", "Spanish (described video)", "Track 3" (1-based).
pub fn track_label(t: &Track, index: usize) -> String {
    let name = match t.language.as_deref() {
        Some(code) => language_name(code),
        None => format!("Track {}", index + 1),
    };
    if t.visual_impaired {
        format!("{name} (described video)")
    } else if t.hearing_impaired {
        format!("{name} (hearing impaired)")
    } else {
        name
    }
}

/// English name of an ISO 639-2 code; unknown codes are shown upper-case.
fn language_name(code: &str) -> String {
    let n = match code.to_ascii_lowercase().as_str() {
        "eng" => "English",
        "spa" => "Spanish",
        "fra" | "fre" => "French",
        "deu" | "ger" => "German",
        "ita" => "Italian",
        "por" => "Portuguese",
        "kor" => "Korean",
        "zho" | "chi" => "Chinese",
        "jpn" => "Japanese",
        "vie" => "Vietnamese",
        "rus" => "Russian",
        "tgl" => "Tagalog",
        "hin" => "Hindi",
        "ara" => "Arabic",
        "qaa" => "Original language",
        _ => return code.to_ascii_uppercase(),
    };
    n.to_string()
}

/// The largest rect of `aspect` (w/h) centred in `area`.
pub fn fit(area: Rect, aspect: f32) -> Rect {
    if !(aspect.is_finite() && aspect > 0.0) || area.height() <= 0.0 {
        return area;
    }
    let (w, h) = if area.width() / area.height() > aspect {
        (area.height() * aspect, area.height())
    } else {
        (area.width(), area.width() / aspect)
    };
    Rect::from_center_size(area.center(), vec2(w, h))
}

/// A text box over the picture; returns its bottom edge.
fn draw_box(ui: &egui::Ui, at: egui::Pos2, text: &str, size: f32, small: bool) -> f32 {
    let g = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(size),
        if small {
            Color32::from_rgb(250, 200, 60)
        } else {
            Color32::WHITE
        },
    );
    let r = Rect::from_min_size(at, g.size()).expand2(vec2(12.0, 8.0));
    ui.painter()
        .rect_filled(r, 6.0, Color32::from_black_alpha(160));
    ui.painter().galley(at, g, Color32::WHITE);
    r.max.y
}

/// A new directory per tune, removed when the ring's last handle drops.
fn shift_dir() -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let id = N.fetch_add(1, Ordering::Relaxed);
    let root = if cfg!(test) {
        std::env::temp_dir().join(format!("tvtunerlink-shift-{}", std::process::id()))
    } else {
        crate::paths::data_dir().join("timeshift")
    };
    root.join(format!("{}-{id}", std::process::id()))
}

/// File playback: sit still while paused, and end the read when stopped.
struct HoldRead<R> {
    inner: R,
    hold: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl<R: Read> Read for HoldRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(0);
            }
            if !self.hold.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        self.inner.read(buf)
    }
}

impl<R: Read + Seek> Seek for HoldRead<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use fake_tuner::{EventKind, FakeTuner};

    fn quiet() -> PlaybackOpts {
        PlaybackOpts {
            hw: HwMode::Off,
            deinterlace: true,
            language: None,
            forced_track: None,
            sound: false,
        }
    }

    fn drive(p: &mut Playback, ctx: &egui::Context, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            p.update(ctx, Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn holding_channel_up_tunes_once() {
        let h = FakeTuner::builder().start().unwrap();
        let dev = device::Device::new(device::Host::parse(&h.api_host()).unwrap());
        let lineup = dev.lineup().unwrap();
        let ctx = egui::Context::default();
        let mut p = Playback::new(quiet(), Instant::now());
        // Five presses inside the debounce window: the banner moves, nothing tunes yet.
        for c in &lineup[..5] {
            p.tune_soon(c, Instant::now());
            p.update(&ctx, Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(p.channel().unwrap().guide_number, "5.1");
        drive(&mut p, &ctx, Duration::from_millis(800));
        let opens: Vec<String> = h
            .events()
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::StreamOpen { channel, .. } => Some(channel),
                _ => None,
            })
            .collect();
        assert_eq!(opens, ["5.1"]);
        p.stop(Instant::now());
    }

    #[test]
    fn the_old_stream_closes_before_the_next_opens() {
        let h = FakeTuner::builder().start().unwrap();
        let dev = device::Device::new(device::Host::parse(&h.api_host()).unwrap());
        let lineup = dev.lineup().unwrap();
        let ctx = egui::Context::default();
        let mut p = Playback::new(quiet(), Instant::now());
        for c in &lineup[..3] {
            p.tune(&ctx, c, Instant::now());
            drive(&mut p, &ctx, Duration::from_millis(300));
        }
        p.stop(Instant::now());
        std::thread::sleep(Duration::from_millis(200));
        // Each open must come after the previous stream's close.
        let mut open_streams = 0i32;
        for e in h.events() {
            match e.kind {
                EventKind::StreamOpen { .. } => {
                    assert_eq!(open_streams, 0, "a stream opened while another was open");
                    open_streams += 1;
                }
                EventKind::StreamClose { .. } => open_streams -= 1,
                _ => {}
            }
        }
        assert_eq!(open_streams, 0);
        assert_eq!(h.active_streams(), 0);
    }

    /// A recording plays from a resume point, reports where it is, steps 10 s, and
    /// says Finished at the end instead of a lost stream.
    #[test]
    fn a_recording_resumes_seeks_and_finishes() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/clips/mpeg2_480i_ac3_20.ts");
        if !path.is_file() {
            assert!(
                std::env::var_os("TVTUNERLINK_REQUIRE_CLIPS").is_none(),
                "missing {}: run ci/make-test-clips.sh",
                path.display()
            );
            eprintln!("SKIP: no clip");
            return;
        }
        let ix = Arc::new(FileIndex::build(&path, &AtomicBool::new(false)).unwrap());
        let len = ix.duration();
        let ctx = egui::Context::default();
        let mut p = Playback::new(quiet(), Instant::now());
        p.play_file(
            &path,
            "Clip",
            7,
            Duration::from_secs(5),
            Some(ix),
            Instant::now(),
        )
        .unwrap();
        let t = p.transport().unwrap();
        assert!(t.is_file && t.can_seek);
        assert_eq!(t.length, Some(len));
        // Starts on the keyframe at or before the resume point.
        assert!(t.position <= Duration::from_secs(5) && t.position >= Duration::from_secs(3));
        drive(&mut p, &ctx, Duration::from_millis(1500));
        let (id, at, ended) = p.file_progress().unwrap();
        assert_eq!(id, 7);
        assert!(!ended);
        assert!(at >= Duration::from_secs(3), "{at:?}");
        assert!(p.seek_step(1));
        let after = p.file_progress().unwrap().1;
        assert!(after >= at + Duration::from_secs(8), "{at:?} -> {after:?}");
        // Past the end: lands on the last keyframe and plays out.
        assert!(p.seek_to(Duration::from_secs(600)));
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end && !p.file_progress().unwrap().2 {
            drive(&mut p, &ctx, Duration::from_millis(100));
        }
        let t = p.transport().unwrap();
        assert!(t.ended, "the recording should finish");
        assert_eq!(t.position, len);
        assert!(
            !matches!(p.state.phase(), Phase::Failed { .. }),
            "not a lost stream"
        );
        p.stop(Instant::now());
    }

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
    fn track_labels() {
        assert_eq!(track_label(&t(Some("eng"), false), 0), "English");
        assert_eq!(
            track_label(&t(Some("spa"), true), 3),
            "Spanish (described video)"
        );
        assert_eq!(track_label(&t(None, false), 2), "Track 3");
        assert_eq!(track_label(&t(Some("nav"), false), 0), "NAV");
    }

    #[test]
    fn letterbox_and_pillarbox() {
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0));
        // 4:3 in 16:9: pillarboxed.
        let r = fit(area, 4.0 / 3.0);
        assert_eq!((r.width(), r.height()), (1200.0, 900.0));
        assert_eq!(r.center(), area.center());
        // 2.39:1 in 16:9: letterboxed.
        let r = fit(area, 2.39);
        assert!((r.width() - 1600.0).abs() < 0.01 && r.height() < 900.0);
        assert_eq!(fit(area, f32::NAN), area);
    }
}
