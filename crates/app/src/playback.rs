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

use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Rect, pos2, vec2};
use eframe::egui_wgpu;

use device::{CancelToken, Channel, Device, StreamOpts, TuneError, TunerStatus, TunerStream};
use video::{
    AudioOut, Codec, Frame, HwMode, Player, PlayerEvent, PlayerOpts, Presenter, StopReason, Track,
};

use crate::audio::Audio;
use crate::jobs::Job;
use crate::render::{FULL_VIEW, VideoCallback};
use crate::state::{Input, Phase, Problem, STILL_TUNING, TuneState};

/// ch± settles this long before tuning.
pub const DEBOUNCE: Duration = Duration::from_millis(400);
/// The channel banner shows this long after a change.
const BANNER: Duration = Duration::from_secs(4);
const VIDEO_ID: u64 = 0;

/// One tuned channel.
struct Session {
    channel: Channel,
    token: CancelToken,
    opening: Option<Receiver<Result<TunerStream, TuneError>>>,
    player: Option<Player>,
    codec: Option<Codec>,
    hw: Option<&'static str>,
    tracks: Vec<Track>,
    track: Option<usize>,
    audio_codec: Option<String>,
}

impl Session {
    /// Close the stream (frees the tuner now) and stop the player threads.
    fn close(&mut self) {
        self.token.cancel();
        if let Some(p) = &self.player {
            p.stop();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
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
            reload_lineup: false,
            opts,
            video_rect: None,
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
        self.session = None; // Drop closes the socket first.
        self.out.reset();
        self.presenter = Presenter::new();
        self.shown = None;
        self.state.on(Input::Stop, now);
    }

    fn start(&mut self, ctx: &egui::Context, c: Channel, now: Instant, how: Input) {
        // Old stream first: shut its socket so the tuner is free for the new request.
        if let Some(mut old) = self.session.take() {
            old.close();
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
            return;
        };
        // The tuner's answer.
        if let Some(rx) = &s.opening {
            match rx.try_recv() {
                Ok(Ok(stream)) => {
                    s.opening = None;
                    log::info!("tuner {} streaming", stream.resource().unwrap_or("?"));
                    self.state.on(Input::Answered, now);
                    let opts = PlayerOpts {
                        hw: self.opts.hw,
                        deinterlace: self.opts.deinterlace,
                        language: self.opts.language.clone(),
                        track: self.opts.forced_track,
                    };
                    s.player = Some(Player::start(stream, self.out.clone(), opts));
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
        if let Some(f) = self.presenter.tick(&self.out, now, 8_000) {
            if self.state.phase() == &Phase::Starting {
                self.state.on(Input::FirstFrame, now);
            }
            let f = Arc::new(f);
            self.upload = Some(f.clone());
            self.shown = Some(f);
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
