//! The window: the connect screen, then the channel list beside the video area.
//!
//! Launch opens on the channel list with the last channel selected; nothing plays until
//! the user picks a channel (so no tuner is taken that another app may need).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Rect, RichText, Sense, Stroke,
    pos2, vec2,
};

use device::{Channel, Device, Discover};

use crate::Args;
use crate::channels::{ChannelList, NumberEntry};
use crate::connect::Connect;
use crate::dvr::{self, Dvr};
use crate::icons::{self, Icon};
use crate::jobs::Job;
use crate::paths;
use crate::playback::{Playback, PlaybackOpts};
use crate::scan::{self, ScanWindow};
use crate::settings::{STORAGE_KEY, Settings};

/// Keys pressed this frame.
struct Keys {
    up: bool,
    down: bool,
    page_up: bool,
    page_down: bool,
    enter: bool,
    esc: bool,
    backspace: bool,
    find: bool,
    mute: bool,
    louder: bool,
    quieter: bool,
    track: bool,
    fullscreen: bool,
    stop: bool,
    pause: bool,
    left: bool,
    right: bool,
    guide: bool,
    home: bool,
}

/// The audio-delay setting's range, ms.
const AUDIO_DELAY_RANGE: std::ops::RangeInclusive<i32> = -500..=500;
/// In full screen the panels come back on a mouse move, for this long.
const PANELS_LINGER: Duration = Duration::from_secs(3);
/// Channel list row, and one row of the guide's time grid.
const LIST_ROW: f32 = 30.0;
const GUIDE_LIST_ROW: f32 = 36.0;
/// The guide starts at the current half hour and shows as many half hours as fit
/// at about this width each, within these bounds.
const GUIDE_STEP: i64 = 30 * 60;
const GUIDE_HALF_HOUR_W: f32 = 200.0;
const GUIDE_MIN_STEPS: i64 = 3;
const GUIDE_MAX_STEPS: i64 = 12;
const GUIDE_NAME_W: f32 = 168.0;
/// The program bar across the top of the controls.
const TIMELINE_H: f32 = 24.0;
/// The live pill keeps one width, live or behind.
const LIVE_PILL_W: f32 = 112.0;
/// Toasts sit this far up from the window's bottom edge: clear of the controls.
const TOAST_LIFT: f32 = 92.0;

/// What the drawer above the controls shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drawer {
    Guide,
    Recordings,
}

pub struct Screenshot {
    pub path: PathBuf,
    pub at: Instant,
    pub requested: bool,
}

type LineupAnswer = Result<Vec<Channel>, device::Error>;

/// A star toggled on the tuner, waiting for its answer.
struct FavJob {
    number: String,
    on: bool,
    job: Job<Result<(), device::Error>>,
}

struct Toast {
    text: String,
    until: Instant,
}

/// The tuner we're connected to.
struct Tuner {
    device: Device,
    info: Discover,
}

pub struct App {
    settings: Settings,
    fresh: bool,
    connect: Option<Connect>,
    tuner: Option<Tuner>,
    list: ChannelList,
    lineup_job: Option<Job<LineupAnswer>>,
    lineup_error: Option<String>,
    fav_jobs: Vec<FavJob>,
    /// The highlighted channel (Enter / double-click plays it).
    selected: Option<String>,
    /// Scroll the list to the selection on the next frame (keyboard moves).
    scroll_to_selected: bool,
    entry: NumberEntry,
    toast: Option<Toast>,
    about_open: bool,
    search_id: egui::Id,
    /// `--channel`: play this once the lineup is in.
    autoplay: Option<String>,
    playback: Playback,
    ctx: egui::Context,
    /// The channel watched before the current one.
    previous: Option<String>,
    fullscreen: bool,
    /// ch± is being held/repeated (previous channel stays the one before the run).
    stepping: bool,
    last_pointer_move: Instant,
    settings_open: bool,
    scan: ScanWindow,
    screenshot: Option<Screenshot>,
    dvr: Dvr,
    /// The guide or the recordings, open above the controls.
    drawer: Option<Drawer>,
    /// Playhead preview while dragging the program block. 0 is the show's
    /// start, 1 is its end.
    scrub: Option<f32>,
    /// Ask before quitting while a capture is running.
    quit_ask: bool,
    /// The user confirmed quit, so the window may close.
    quit_ready: bool,
    /// The tuner came back with an empty lineup and we have not asked to scan yet.
    scan_ask: bool,
    /// A recording the user asked to delete, waiting for them to confirm.
    delete_ask: Option<u64>,
    /// The recording playing at the last save of its place: id, position, ended,
    /// and when it was saved.
    progress: Option<(u64, Duration, bool, Instant)>,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings: Settings,
        args: Args,
        screenshot: Option<Screenshot>,
    ) -> anyhow::Result<Self> {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        paths::clear_stale_timeshift();
        let rs = cc
            .wgpu_render_state
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the wgpu renderer is required"))?;
        crate::render::VideoRenderer::install(rs);
        let hw = args.hw.unwrap_or(if settings.hw_decoding {
            video::HwMode::Auto
        } else {
            video::HwMode::Off
        });
        let deinterlace = std::env::var("TVTUNERLINK_DEINTERLACE").map_or(true, |v| v != "off");
        let playback = Playback::new(
            PlaybackOpts {
                hw,
                deinterlace,
                language: settings.language.clone(),
                forced_track: args.audio_track,
                sound: true,
            },
            Instant::now(),
        );
        let host = args.host.clone().or_else(|| settings.host.clone());
        let connect = Connect::new(&cc.egui_ctx, host.clone(), host.is_some());
        let mut list = ChannelList::new(Vec::new());
        list.set_favorites_only(settings.favorites_only);
        Ok(Self {
            selected: settings.last_channel.clone(),
            settings,
            fresh: args.fresh,
            connect: Some(connect),
            tuner: None,
            list,
            lineup_job: None,
            lineup_error: None,
            fav_jobs: Vec::new(),
            scroll_to_selected: true,
            entry: NumberEntry::default(),
            toast: None,
            about_open: false,
            search_id: egui::Id::unique("channel-search"),
            autoplay: args.channel,
            screenshot,
            playback,
            ctx: cc.egui_ctx.clone(),
            previous: None,
            fullscreen: false,
            stepping: false,
            last_pointer_move: Instant::now(),
            settings_open: false,
            scan: ScanWindow::default(),
            dvr: Dvr::open(paths::data_dir()),
            drawer: None,
            scrub: None,
            quit_ask: false,
            quit_ready: false,
            scan_ask: false,
            delete_ask: None,
            progress: None,
        })
    }

    fn connected(&mut self, ctx: &egui::Context, device: Device, info: Discover) {
        log::info!(
            "connected to {} ({})",
            info.display_name(),
            info.model_number.as_deref().unwrap_or("?")
        );
        self.settings.host = Some(device.host().netloc().to_string());
        self.playback.set_device(Some(device.clone()));
        self.scan.set_device(Some(device.clone()));
        // A scan already running on the tuner (its web page, another app): show it.
        self.scan.check_running(ctx);
        let auth = info.device_auth.clone();
        self.tuner = Some(Tuner { device, info });
        self.connect = None;
        self.dvr.ensure_guide(ctx, auth.as_deref());
        self.reload_lineup(ctx);
    }

    fn reload_lineup(&mut self, ctx: &egui::Context) {
        if let Some(t) = &self.tuner {
            let d = t.device.clone();
            self.lineup_job = Some(Job::spawn(ctx, move || d.lineup()));
        }
    }

    fn change_tuner(&mut self, ctx: &egui::Context) {
        self.playback.stop(Instant::now());
        self.scan.set_device(None);
        self.tuner = None;
        self.list.set_lineup(Vec::new());
        self.connect = Some(Connect::new(ctx, self.settings.host.clone(), false));
    }

    fn poll_jobs(&mut self) {
        if let Some(j) = &self.lineup_job
            && let Some(answer) = j.poll()
        {
            self.lineup_job = None;
            match answer {
                Ok(l) => {
                    self.lineup_error = None;
                    let empty = l.is_empty();
                    self.list.set_lineup(l);
                    if empty && !self.settings.scanned {
                        self.scan_ask = true;
                    } else if !empty {
                        self.scan_ask = false;
                    }
                    self.scroll_to_selected = true;
                    if self
                        .selected
                        .as_deref()
                        .and_then(|n| self.list.get(n))
                        .is_none()
                    {
                        self.selected = self.list.step(None, 1).map(|c| c.guide_number.clone());
                    }
                }
                Err(e) => self.lineup_error = Some(e.to_string()),
            }
        }
        let mut done = Vec::new();
        for (i, f) in self.fav_jobs.iter().enumerate() {
            if let Some(r) = f.job.poll() {
                done.push((i, r));
            }
        }
        for (i, r) in done.into_iter().rev() {
            let f = self.fav_jobs.remove(i);
            if let Some(msg) = favorite_answer(&mut self.list, &f.number, f.on, r) {
                self.toast(msg);
            }
        }
    }

    fn toast(&mut self, text: String) {
        log::warn!("{text}");
        self.toast = Some(Toast {
            text,
            until: Instant::now() + Duration::from_secs(5),
        });
    }

    /// Star / un-star on the tuner: shown at once, reverted if the tuner refuses.
    fn toggle_favorite(&mut self, ctx: &egui::Context, number: &str) {
        let Some(t) = &self.tuner else { return };
        let Some(c) = self.list.get(number) else {
            return;
        };
        let on = !c.is_favorite();
        self.list.set_favorite(number, on);
        let (d, n) = (t.device.clone(), number.to_string());
        self.fav_jobs.push(FavJob {
            number: number.to_string(),
            on,
            job: Job::spawn(ctx, move || d.set_favorite(&n, on)),
        });
    }

    fn select(&mut self, number: &str) {
        self.selected = Some(number.to_string());
        self.settings.last_channel = Some(number.to_string());
        self.scroll_to_selected = true;
    }

    /// Play a channel now (from the list, Enter, a typed number).
    fn play(&mut self, number: &str) {
        self.select(number);
        if let Some(cur) = self.playback.channel().map(|c| c.guide_number.clone())
            && cur != number
        {
            self.previous = Some(cur);
        }
        if let Some(c) = self.list.get(number).cloned() {
            self.playback.tune(&self.ctx, &c, Instant::now());
        }
    }

    /// Channel up/down: while watching it tunes (debounced); otherwise it moves the
    /// selection only.
    fn step(&mut self, delta: i32) {
        let from = self
            .playback
            .channel()
            .map(|c| c.guide_number.clone())
            .or(self.selected.clone());
        let Some(c) = self.list.step(from.as_deref(), delta).cloned() else {
            return;
        };
        self.select(&c.guide_number);
        if self.playback.is_active() {
            if let Some(cur) = self.playback.channel().map(|c| c.guide_number.clone()) {
                // Only the channel the user settles on counts as "previous".
                if self.previous.is_none() || !self.stepping {
                    self.previous = Some(cur);
                }
            }
            self.stepping = true;
            self.playback.tune_soon(&c, Instant::now());
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let focused = ctx.memory(|m| m.focused());
        let typing_search = focused == Some(self.search_id);
        if focused.is_some_and(|f| f != self.search_id) {
            return; // another text field (settings) has the keyboard
        }
        let now = Instant::now();
        let mut digits = Vec::new();
        let k = ctx.input(|i| {
            if !typing_search {
                for e in &i.events {
                    if let egui::Event::Text(t) = e {
                        digits.extend(t.chars().filter(|c| c.is_ascii_digit() || *c == '.'));
                    }
                }
            }
            let p = |key| i.key_pressed(key);
            // Letter keys only when not typing in the search box.
            let letter = |key| !typing_search && !i.modifiers.command && i.key_pressed(key);
            Keys {
                up: p(Key::ArrowUp),
                down: p(Key::ArrowDown),
                page_up: p(Key::PageUp),
                page_down: p(Key::PageDown),
                enter: p(Key::Enter),
                esc: p(Key::Escape),
                backspace: !typing_search && p(Key::Backspace),
                find: i.modifiers.command && p(Key::F),
                mute: letter(Key::M),
                louder: letter(Key::Plus) || letter(Key::Equals),
                quieter: letter(Key::Minus),
                track: letter(Key::A),
                fullscreen: letter(Key::F),
                stop: letter(Key::S),
                pause: !typing_search && p(Key::Space),
                left: !typing_search && p(Key::ArrowLeft),
                right: !typing_search && p(Key::ArrowRight),
                guide: letter(Key::G),
                home: !typing_search && p(Key::Home),
            }
        });
        if k.find {
            ctx.memory_mut(|m| m.request_focus(self.search_id));
        }
        for c in digits {
            self.entry.push(c, now);
        }
        if k.esc {
            if self.entry.is_active(now) {
                self.entry.clear();
            } else if typing_search {
                ctx.memory_mut(|m| m.surrender_focus(self.search_id));
            } else if self.fullscreen {
                self.set_fullscreen(ctx, false);
            } else if self.drawer.is_some() {
                self.drawer = None;
            }
        }
        if k.guide {
            self.toggle_drawer(Drawer::Guide);
        }
        if k.home && self.playback.file_progress().is_some() {
            self.playback.seek_to(Duration::ZERO);
        }
        if k.backspace {
            if self.entry.is_active(now) {
                self.entry.backspace();
            } else {
                self.previous_channel();
            }
        }
        if k.enter {
            if self.entry.is_active(now) {
                let typed = self.entry.take();
                match self
                    .list
                    .resolve_number(&typed)
                    .map(|c| c.guide_number.clone())
                {
                    Some(n) => self.play(&n),
                    None => self.toast(format!("No channel {typed}")),
                }
            } else if let Some(n) = self.selected.clone() {
                self.play(&n);
            }
        }
        let delta = match (k.up, k.down, k.page_up, k.page_down) {
            (true, ..) => -1,
            (_, true, ..) => 1,
            (_, _, true, _) => -10,
            (.., true) => 10,
            _ => 0,
        };
        if delta != 0 {
            self.step(delta);
        }
        if k.mute {
            self.settings.muted = !self.settings.muted;
        }
        if k.louder || k.quieter {
            let d = if k.louder { 0.05 } else { -0.05 };
            self.settings.volume = (self.settings.volume + d).clamp(0.0, 1.0);
            self.settings.muted = false;
        }
        if k.track {
            self.cycle_track();
        }
        if k.fullscreen {
            self.set_fullscreen(ctx, !self.fullscreen);
        }
        if k.stop {
            self.playback.stop(now);
        }
        if k.pause
            && !self.entry.is_active(now)
            && self.playback.is_active()
            && !self.playback.toggle_pause()
        {
            self.toast("Pause needs the rewind buffer".into());
        }
        if (k.left || k.right) && !self.entry.is_active(now) && self.playback.is_active() {
            let delta = if k.left { -1 } else { 1 };
            if !self.playback.seek_step(delta) {
                self.toast("Seek is for live TV".into());
            }
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    /// Back to the channel watched before this one (Backspace, like a remote's "last").
    fn previous_channel(&mut self) {
        if let Some(p) = self.previous.clone() {
            self.play(&p);
        }
    }

    fn cycle_track(&mut self) {
        let (tracks, cur) = self.playback.tracks();
        if tracks.len() < 2 {
            return;
        }
        let next = cur.map_or(0, |c| (c + 1) % tracks.len());
        self.pick_track(next);
    }

    fn pick_track(&mut self, i: usize) {
        if let Some(lang) = self.playback.set_track(i) {
            // Remembered: the next channel starts in this language when it has it.
            self.settings.language = Some(lang.clone());
            self.playback.opts.language = Some(lang);
        }
        let (tracks, _) = self.playback.tracks();
        if let Some(t) = tracks.get(i) {
            self.toast(format!("Audio: {}", crate::playback::track_label(t, i)));
        }
    }

    /// The bar under the picture. The current program runs across the top, full width;
    /// the buttons sit below it in groups: playback and live, channels, record, what's
    /// on, the guide and recordings, then sound and full screen. Each key is unchanged.
    fn controls(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        let transport = self.playback.transport();
        let playing = transport.is_some();
        let paused = transport.as_ref().is_some_and(|t| t.paused);
        let can_seek = transport.as_ref().is_some_and(|t| t.can_seek);
        let live_number = self.playback.live_channel().map(|c| c.guide_number.clone());
        let recording_here = live_number
            .as_ref()
            .is_some_and(|n| self.dvr.is_recording(n));
        let show = live_number.as_deref().and_then(|n| {
            self.dvr.on_air(n).map(|p| ProgramMark {
                title: p.title.clone(),
                start: p.start,
                stop: p.stop,
            })
        });
        let up_next = show.as_ref().and_then(|_| {
            live_number
                .as_deref()
                .and_then(|n| self.dvr.up_next(n).map(|p| (p.title.clone(), p.start)))
        });

        match transport.as_ref() {
            Some(t) if t.is_file => {
                let title = self
                    .playback
                    .channel()
                    .map(|c| c.guide_name.clone())
                    .unwrap_or_default();
                if let Some(at) = file_block(
                    ui,
                    ui.available_width(),
                    TIMELINE_H,
                    t,
                    &title,
                    &mut self.scrub,
                ) {
                    self.playback.seek_to(at);
                }
            }
            _ => {
                if let Some(behind) = program_block(
                    ui,
                    ui.available_width(),
                    TIMELINE_H,
                    transport.as_ref(),
                    show.as_ref(),
                    &mut self.scrub,
                ) {
                    self.playback.seek_behind(behind);
                }
            }
        }
        ui.add_space(2.0);

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if icons::button(ui, playing, "Stop (S)", Icon::Stop, None).clicked() {
                self.playback.stop(now);
            }
            let (pause_tip, pause_icon) = if paused {
                ("Resume (Space)", Icon::Play)
            } else {
                ("Pause (Space)", Icon::Pause)
            };
            if icons::button(ui, playing, pause_tip, pause_icon, None).clicked() {
                self.playback.toggle_pause();
            }
            if icons::button(
                ui,
                can_seek,
                "Back 10 seconds (←). Home: start of a recording",
                Icon::Back10,
                None,
            )
            .clicked()
            {
                self.playback.seek_step(-1);
            }
            if icons::button(
                ui,
                can_seek,
                "Forward 10 seconds (→)",
                Icon::Forward10,
                None,
            )
            .clicked()
            {
                self.playback.seek_step(1);
            }
            ui.add_space(4.0);
            let on_file = transport.as_ref().is_some_and(|t| t.is_file);
            if on_file {
                let back = self.selected.clone();
                let tip = match &back {
                    Some(n) => format!("Stop the recording and watch {n} live"),
                    None => "Stop the recording and go back to live TV".into(),
                };
                if back_to_live_pill(ui, &tip).clicked() {
                    self.save_progress(true);
                    match back {
                        Some(n) => self.play(&n),
                        None => self.playback.stop(now),
                    }
                }
            } else if live_pill(ui, transport.as_ref()).clicked() {
                self.playback.jump_live();
            }

            group_gap(ui);
            if icons::button(ui, true, "Channel up (↑ / PgUp)", Icon::ChannelUp, None).clicked() {
                self.step(-1);
            }
            ui.label(RichText::new("CH").small().strong());
            if icons::button(ui, true, "Channel down (↓ / PgDn)", Icon::ChannelDown, None).clicked()
            {
                self.step(1);
            }
            let back = self.previous.clone();
            let (back_label, back_tip) = match &back {
                Some(b) => (b.clone(), format!("Back to {b} (Backspace)")),
                None => (
                    "Last".to_string(),
                    "Back to the channel you watched before (Backspace)".to_string(),
                ),
            };
            if icons::labeled(
                ui,
                back.is_some(),
                false,
                &back_tip,
                Icon::Back,
                &back_label,
                None,
            )
            .clicked()
            {
                self.previous_channel();
            }

            group_gap(ui);
            let (rec_label, rec_tip) = if recording_here {
                (
                    "Stop recording",
                    "Stop recording this channel. What's saved so far is kept under Recordings.",
                )
            } else {
                (
                    "Record",
                    "Record the program on now, until it ends (an hour without guide \
                     data). The app has to stay open.",
                )
            };
            let r = icons::labeled(
                ui,
                live_number.is_some(),
                false,
                rec_tip,
                Icon::Record { on: recording_here },
                rec_label,
                Some(icons::REC),
            );
            if r.clicked()
                && let Some(n) = live_number.as_deref()
                && let Some(id) = self.dvr.recording_on(n)
            {
                self.stop_recording(id);
            } else if r.clicked()
                && let Some(n) = live_number.as_deref()
                && let Some(c) = self.list.get(n).cloned()
            {
                if c.is_drm() {
                    self.toast("Copy-protected channels can't be recorded".into());
                } else {
                    match self.dvr.record_show(&c.guide_number, &c.guide_name) {
                        Ok((title, Some(stop))) => self.toast(format!(
                            "Recording {title} until {}",
                            dvr::format_clock(stop)
                        )),
                        Ok((title, None)) => self.toast(format!("Recording {title} for an hour")),
                        Err(e) => self.toast(e),
                    }
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let (fs_tip, fs_icon) = if self.fullscreen {
                    ("Exit full screen (F)", Icon::ExitFullscreen)
                } else {
                    (
                        "Full screen (F, or double-click the picture)",
                        Icon::Fullscreen,
                    )
                };
                if icons::button(ui, true, fs_tip, fs_icon, None).clicked() {
                    let on = !self.fullscreen;
                    self.set_fullscreen(&ctx, on);
                }
                let (tracks, cur) = self.playback.tracks();
                let labels: Vec<String> = tracks
                    .iter()
                    .enumerate()
                    .map(|(i, t)| crate::playback::track_label(t, i))
                    .collect();
                let mut pick = None;
                ui.add_enabled_ui(labels.len() > 1, |ui| {
                    egui::ComboBox::from_id_salt("audio-track")
                        .width(110.0)
                        .selected_text(
                            cur.and_then(|c| labels.get(c).cloned())
                                .unwrap_or_else(|| "Audio".into()),
                        )
                        .show_ui(ui, |ui| {
                            for (i, l) in labels.iter().enumerate() {
                                if ui.selectable_label(cur == Some(i), l).clicked() {
                                    pick = Some(i);
                                }
                            }
                        })
                        .response
                        .on_hover_text("Audio track (A)");
                });
                if let Some(i) = pick {
                    self.pick_track(i);
                }
                let mut vol = self.settings.volume * 100.0;
                ui.allocate_ui(vec2(90.0, icons::HIT), |ui| {
                    ui.spacing_mut().slider_width = 90.0;
                    if ui
                        .add(
                            egui::Slider::new(&mut vol, 0.0..=100.0)
                                .show_value(false)
                                .trailing_fill(true),
                        )
                        .on_hover_text(format!("Volume {vol:.0} % (+/−)"))
                        .changed()
                    {
                        self.settings.volume = vol / 100.0;
                        self.settings.muted = false;
                    }
                });
                let (mute_tip, mute_icon) = if self.settings.muted {
                    ("Unmute (M)", Icon::Mute)
                } else {
                    ("Mute (M)", Icon::Speaker)
                };
                if icons::button(ui, true, mute_tip, mute_icon, None).clicked() {
                    self.settings.muted = !self.settings.muted;
                }

                group_gap(ui);
                let on_rec = self.drawer == Some(Drawer::Recordings);
                if icons::labeled(
                    ui,
                    true,
                    on_rec,
                    "Scheduled and finished recordings",
                    Icon::Recordings,
                    "Recordings",
                    None,
                )
                .clicked()
                {
                    self.toggle_drawer(Drawer::Recordings);
                }
                let on_guide = self.drawer == Some(Drawer::Guide);
                if icons::labeled(
                    ui,
                    true,
                    on_guide,
                    "What's on now and next, for every channel (G)",
                    Icon::Guide,
                    "Guide",
                    None,
                )
                .clicked()
                {
                    self.toggle_drawer(Drawer::Guide);
                }
                group_gap(ui);

                // What's on, in whatever room is left between the groups.
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let rec = self
                        .playback
                        .file_progress()
                        .and_then(|(id, ..)| self.dvr.slots().iter().find(|s| s.id == id));
                    match (self.playback.channel(), rec) {
                        (_, Some(r)) => {
                            ui.add(
                                egui::Label::new(RichText::new(&r.title).strong())
                                    .selectable(false)
                                    .truncate(),
                            );
                            let from = if r.channel_name.is_empty() {
                                r.guide_number.clone()
                            } else {
                                format!("{} {}", r.guide_number, r.channel_name)
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "Recorded {} on {from}",
                                        dvr::format_when(r.start)
                                    ))
                                    .weak(),
                                )
                                .selectable(false)
                                .truncate(),
                            );
                        }
                        (Some(c), None) => {
                            let name = if c.guide_number.is_empty() {
                                c.guide_name.clone()
                            } else {
                                format!("{}  {}", c.guide_number, c.guide_name)
                            };
                            ui.add(
                                egui::Label::new(RichText::new(name).strong())
                                    .selectable(false)
                                    .truncate(),
                            );
                            if let Some((title, start)) = &up_next {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "Next {}  {title}",
                                            dvr::format_clock(*start)
                                        ))
                                        .weak(),
                                    )
                                    .selectable(false)
                                    .truncate(),
                                )
                                .on_hover_text(format!(
                                    "Up next at {}: {title}",
                                    dvr::format_clock(*start)
                                ));
                            }
                        }
                        (None, None) => {
                            ui.add(
                                egui::Label::new(RichText::new("Nothing playing").weak())
                                    .selectable(false)
                                    .truncate(),
                            );
                        }
                    }
                });
            });
        });
    }

    /// Play a finished recording from `at`, seeking with its index when it has one.
    fn play_recording(&mut self, id: u64, at: Duration) {
        let Some(r) = self.dvr.slots().iter().find(|s| s.id == id).cloned() else {
            return;
        };
        let Some(path) = r.path.clone() else { return };
        self.save_progress(true);
        let index = self.dvr.index(id);
        if let Err(e) = self.playback.play_file(
            std::path::Path::new(&path),
            &r.title,
            id,
            at,
            index,
            Instant::now(),
        ) {
            self.toast(format!("Can't play {}: {e}", r.title));
        }
    }

    /// Remember where the recording on screen is: every few seconds while it plays,
    /// and once more (`now`) when it stops or another one starts. Near the end
    /// counts as watched, and the next play starts over.
    fn save_progress(&mut self, force: bool) {
        let current = self.playback.file_progress();
        // The recording that was playing stopped, or another one replaced it: it
        // keeps the last place we saw.
        if let Some((id, pos, watched, _)) = self.progress
            && current.is_none_or(|(c, ..)| c != id)
        {
            self.dvr.set_progress(id, pos, watched);
            self.progress = None;
        }
        let Some((id, pos, ended)) = current else {
            return;
        };
        let length = self.playback.transport().and_then(|t| t.length);
        let watched = ended || length.is_some_and(|l| near_end(pos, l));
        let due = force
            || watched
            || self
                .progress
                .is_none_or(|p| p.3.elapsed() >= Duration::from_secs(10));
        if due {
            self.dvr.set_progress(id, pos, watched);
            self.progress = Some((id, pos, watched, Instant::now()));
        } else if let Some(p) = self.progress.as_mut() {
            p.1 = pos;
            p.2 = watched;
        }
    }

    /// Confirm before a recording's file is deleted.
    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(id) = self.delete_ask else { return };
        let Some(r) = self.dvr.slots().iter().find(|s| s.id == id).cloned() else {
            self.delete_ask = None;
            return;
        };
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new("Delete recording")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                let size = r
                    .size_bytes
                    .map(|b| format!(" ({})", dvr::format_size(b)))
                    .unwrap_or_default();
                ui.label(format!("Delete “{}”{size}? This can't be undone.", r.title));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Delete").color(Color32::from_rgb(235, 110, 100)))
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button("Keep").clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            self.delete_ask = None;
            if self.playback.file_progress().is_some_and(|(p, ..)| p == id) {
                self.playback.stop(Instant::now());
                self.progress = None;
            }
            match self.dvr.delete(id) {
                Ok(title) => self.toast(format!("Deleted {title}")),
                Err(e) => self.toast(e),
            }
        } else if cancel {
            self.delete_ask = None;
        }
    }

    fn stop_recording(&mut self, id: u64) {
        if let Some(title) = self.dvr.stop(id) {
            self.toast(format!(
                "Stopped recording {title}. It's saved under Recordings."
            ));
        }
    }

    /// Open a drawer, switch to it, or close it when it's already the one showing.
    fn toggle_drawer(&mut self, which: Drawer) {
        if self.drawer == Some(which) {
            self.drawer = None;
        } else {
            self.drawer = Some(which);
            self.scroll_to_selected = true;
        }
    }

    fn tick_dvr(&mut self, ctx: &egui::Context) -> Vec<String> {
        let (count, auth) = match &self.tuner {
            Some(t) => (t.info.tuner_count.unwrap_or(1), t.info.device_auth.clone()),
            None => (1, None),
        };
        if self.tuner.is_some() {
            self.dvr.ensure_guide(ctx, auth.as_deref());
        }
        let live = self.playback.live_channel().map(|c| dvr::Live {
            guide_number: c.guide_number.clone(),
            sharing: self.playback.share_tee().is_some(),
            adopted: self.playback.adopted_count(),
        });
        let share = self.playback.share_tee();
        let device = self.tuner.as_ref().map(|t| t.device.clone());
        let numbers: Vec<String> = self
            .dvr
            .slots()
            .iter()
            .filter(|s| s.is_open())
            .map(|s| s.guide_number.clone())
            .collect();
        let ready = self.list.len_all() > 0;
        let snaps: Vec<(String, dvr::Chan)> = numbers
            .iter()
            .filter_map(|n| {
                let c = self.list.get(n)?;
                Some((
                    n.clone(),
                    dvr::Chan {
                        url: c.url.clone(),
                        drm: c.is_drm(),
                        name: c.guide_name.clone(),
                    },
                ))
            })
            .collect();
        let drive = dvr::Drive {
            device: device.as_ref(),
            tuner_count: count,
            live: live.as_ref(),
            share_tee: share,
            lineup_ready: ready,
        };
        self.dvr.tick(&drive, |n| {
            snaps
                .iter()
                .find(|(num, _)| num == n)
                .map(|(_, ch)| dvr::Chan {
                    url: ch.url.clone(),
                    drm: ch.drm,
                    name: ch.name.clone(),
                })
        })
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
        let mut open_scan = false;
        let mut change_tuner = false;
        let mut open_about = false;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.checkbox(&mut self.settings.hw_decoding, "Hardware video decoding")
                    .on_hover_text("Use the graphics card's decoder when it has one. Applies from the next channel change.");
                let hw = if self.settings.hw_decoding {
                    video::HwMode::Auto
                } else {
                    video::HwMode::Off
                };
                self.playback.opts.hw = hw;
                ui.add_space(8.0);
                ui.label("Audio delay (Bluetooth, AirPlay speakers)");
                let r = ui.add(
                    egui::Slider::new(&mut self.settings.audio_delay_ms, AUDIO_DELAY_RANGE)
                        .suffix(" ms"),
                );
                if r.changed() {
                    self.playback.set_audio_delay(self.settings.audio_delay_ms);
                }
                ui.label(
                    RichText::new("If lips move before you hear the words, increase it.")
                        .small()
                        .weak(),
                );
                ui.add_space(8.0);
                ui.separator();
                ui.label(RichText::new("Channels").strong());
                if ui
                    .button("Scan channels")
                    .on_hover_text(
                        "Find the channels the tuner can receive (replaces the lineup; asks first)",
                    )
                    .clicked()
                {
                    open_scan = true;
                }
                ui.label(
                    RichText::new("Replaces the lineup. The tuner asks you to confirm first.")
                        .small()
                        .weak(),
                );
                ui.add_space(8.0);
                ui.separator();
                if ui.button("Change tuner").clicked() {
                    change_tuner = true;
                }
                if ui.button("About").clicked() {
                    open_about = true;
                }
            });
        self.settings_open = open;
        if open_scan {
            self.scan.open(ctx);
        }
        if change_tuner {
            self.change_tuner(ctx);
        }
        if open_about {
            self.about_open = true;
        }
    }

    /// Hold the window open while a capture is running, until the user confirms.
    fn guard_close(&mut self, ctx: &egui::Context) {
        let close = ctx.input(|i| i.viewport().close_requested());
        if !close || self.quit_ready {
            return;
        }
        if self.dvr.recording_titles().is_empty() {
            return;
        }
        self.quit_ask = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
    }

    fn quit_dialog(&mut self, ctx: &egui::Context) {
        if !self.quit_ask {
            return;
        }
        let titles = self.dvr.recording_titles();
        let named = match titles.as_slice() {
            [] => "A recording is still running.".to_string(),
            [(_, title)] => format!("“{title}” is still recording."),
            many => {
                let list = many
                    .iter()
                    .map(|(_, title)| format!("“{title}”"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{list} are still recording.")
            }
        };
        let mut quit = false;
        let mut stay = false;
        egui::Window::new("Recording in progress")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(format!(
                    "{named} Quit and stop it? The file saved so far is kept."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Quit").clicked() {
                        quit = true;
                    }
                    if ui.button("Stay").clicked() {
                        stay = true;
                    }
                });
            });
        if quit {
            self.dvr.stop_in_progress();
            self.quit_ready = true;
            self.quit_ask = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if stay {
            self.quit_ask = false;
        }
    }

    /// Once, when a connected tuner has no channels yet.
    fn scan_prompt(&mut self, ctx: &egui::Context) {
        if !self.scan_ask {
            return;
        }
        let mut scan_now = false;
        let mut dismiss = false;
        egui::Window::new("Scan channels")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label("This tuner has no channels yet. Scan now to find what it can receive?");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Scan now").clicked() {
                        scan_now = true;
                    }
                    if ui.button("Not now").clicked() {
                        dismiss = true;
                    }
                });
            });
        if scan_now {
            self.settings.scanned = true;
            self.scan_ask = false;
            self.scan.open(ctx);
        } else if dismiss {
            self.settings.scanned = true;
            self.scan_ask = false;
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            if let Some(t) = &self.tuner {
                ui.label(RichText::new(t.info.display_name()).strong());
                if let Some(m) = &t.info.model_number {
                    ui.label(RichText::new(m).weak());
                }
                ui.label(RichText::new(t.device.host().to_string()).weak().small());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::button_sized(ui, 28.0, true, "Settings", Icon::Settings, None).clicked() {
                    self.settings_open = true;
                }
                if let scan::Stage::Running { progress, .. } = &self.scan.flow.stage
                    && ui
                        .button(format!("Scanning {progress} %"))
                        .on_hover_text("Channel scan in progress. Open it to stop.")
                        .clicked()
                {
                    self.scan.open(&ctx);
                }
            });
        });
    }

    /// The channel list: search, the favorites filter, and one row per channel with
    /// what's on now. The full guide is in the drawer above the controls.
    fn sidebar(&mut self, ui: &mut egui::Ui, scroll: bool) {
        let ctx = ui.ctx().clone();
        ui.add_space(6.0);
        let mut search = self.list.search().to_string();
        let r = ui.add(
            egui::TextEdit::singleline(&mut search)
                .hint_text("Search channels  (Ctrl/⌘+F)")
                .desired_width(f32::INFINITY)
                .id(self.search_id),
        );
        if r.changed() {
            self.list.set_search(&search);
        }
        ui.horizontal(|ui| {
            let mut fav = self.list.favorites_only();
            if ui
                .toggle_value(&mut fav, "★ Favorites")
                .on_hover_text("Show only favorite channels")
                .changed()
            {
                self.list.set_favorites_only(fav);
                self.settings.favorites_only = fav;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} of {}",
                        self.list.visible_len(),
                        self.list.len_all()
                    ))
                    .weak()
                    .small(),
                );
            });
        });
        ui.separator();
        if !self.list_ready(ui, &ctx) {
            return;
        }
        let rows: Vec<Channel> = self.list.visible().cloned().collect();
        let recording: Vec<bool> = rows
            .iter()
            .map(|c| self.dvr.is_recording(&c.guide_number))
            .collect();
        let compact: Vec<String> = rows
            .iter()
            .map(|c| {
                self.dvr
                    .on_now_title(&c.guide_number)
                    .map(|t| format!("{}  ·  {t}", c.guide_name))
                    .unwrap_or_else(|| c.guide_name.clone())
            })
            .collect();
        let mut action = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW, rows.len(), |ui, range| {
                let start = range.start;
                for (i, c) in rows[start..range.end].iter().enumerate() {
                    let index = start + i;
                    let hits = draw_channel_row(
                        ui,
                        &ChannelDraw {
                            channel: c,
                            selected: self.selected.as_deref() == Some(c.guide_number.as_str()),
                            recording: recording[index],
                            compact_title: &compact[index],
                            scroll,
                        },
                    );
                    if let Some(a) = row_action(c, hits) {
                        action.get_or_insert(a);
                    }
                }
            });
        if let Some(a) = action {
            self.apply_row_action(&ctx, a);
        }
    }

    /// Loading, an error, or an empty lineup: say so and return false.
    fn list_ready(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> bool {
        if self.lineup_job.is_some() && self.list.len_all() == 0 {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading channels…");
            });
            return false;
        }
        if let Some(e) = self.lineup_error.clone() {
            ui.label(RichText::new(e).color(Color32::from_rgb(235, 110, 100)));
            if ui.button("Retry").clicked() {
                self.reload_lineup(ctx);
            }
            return false;
        }
        if self.list.len_all() == 0 {
            ui.label("This tuner has no channels. Scan channels in Settings.");
            return false;
        }
        if self.list.visible_len() == 0 {
            ui.label(RichText::new("No channels match.").weak());
            return false;
        }
        true
    }

    fn apply_row_action(&mut self, ctx: &egui::Context, action: RowAction) {
        match action {
            RowAction::Star(n) => self.toggle_favorite(ctx, &n),
            RowAction::Schedule {
                number,
                title,
                start,
                stop,
                weekly,
            } => match self.dvr.schedule(
                &number,
                &self
                    .list
                    .get(&number)
                    .map(|c| c.guide_name.clone())
                    .unwrap_or_default(),
                &title,
                start,
                stop,
                weekly,
            ) {
                Ok(()) => self.toast(format!("Scheduled {title}")),
                Err(e) => self.toast(e),
            },
            RowAction::Play(n) => self.play(&n),
            RowAction::Select(n) => self.select(&n),
        }
    }

    /// The drawer above the controls: tabs for the guide and the recordings.
    fn drawer(&mut self, ui: &mut egui::Ui, which: Drawer, scroll: bool) {
        let mut tab = which;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut tab, Drawer::Guide, RichText::new("Guide").strong())
                .on_hover_text("G");
            ui.selectable_value(
                &mut tab,
                Drawer::Recordings,
                RichText::new("Recordings").strong(),
            );
            ui.add_space(12.0);
            match tab {
                Drawer::Guide => {
                    if let Some(err) = self.dvr.guide_error() {
                        ui.label(
                            RichText::new(err)
                                .small()
                                .color(Color32::from_rgb(235, 110, 100)),
                        );
                    } else {
                        ui.label(
                            RichText::new(
                                "Double-click to watch  ·  Right-click a program to record it",
                            )
                            .small()
                            .weak(),
                        );
                    }
                }
                Drawer::Recordings => {
                    let st = self.dvr.storage();
                    let mut line = format!(
                        "{} recording{}  ·  {}",
                        st.count,
                        if st.count == 1 { "" } else { "s" },
                        dvr::format_size(st.bytes)
                    );
                    if let Some(free) = st.free {
                        line.push_str(&format!("  ·  {} free", dvr::format_size(free)));
                    }
                    ui.label(RichText::new(line).small())
                        .on_hover_text("Recordings run while the app is open.");
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("✕").frame(false))
                    .on_hover_text("Close (Esc)")
                    .clicked()
                {
                    self.drawer = None;
                }
            });
        });
        if self.drawer.is_some() {
            self.drawer = Some(tab);
        }
        ui.separator();
        match tab {
            Drawer::Guide => self.guide_grid(ui, scroll),
            Drawer::Recordings => {
                let slots: Vec<device::Recording> = self.dvr.slots().to_vec();
                let playing = self.playback.file_progress().map(|(id, ..)| id);
                match recordings_table(ui, &slots, playing) {
                    Some(RecAction::Play { id, at }) => self.play_recording(id, at),
                    Some(RecAction::Stop(id)) => self.stop_recording(id),
                    Some(RecAction::Cancel(id)) => {
                        if let Some(title) = self.dvr.cancel(id) {
                            self.toast(format!("Cancelled {title}"));
                        }
                    }
                    Some(RecAction::Delete(id)) => self.delete_ask = Some(id),
                    None => {}
                }
            }
        }
    }

    /// Every visible channel against time, from the current half hour on. The window
    /// grows with the drawer's width so programs keep readable blocks.
    fn guide_grid(&mut self, ui: &mut egui::Ui, scroll: bool) {
        let ctx = ui.ctx().clone();
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        if !self.list_ready(ui, &ctx) {
            return;
        }
        let rows: Vec<Channel> = self.list.visible().cloned().collect();
        let now_unix = crate::ingest::unix_now();
        let gutter = ui.spacing().scroll.allocated_width();
        let content_w = (ui.available_width() - gutter).max(1.0);
        let (win_start, win_end) = guide_window(now_unix, content_w - GUIDE_NAME_W);
        let cells: Vec<Vec<Snap>> = rows
            .iter()
            .map(|c| {
                self.dvr
                    .programs_between(&c.guide_number, win_start, win_end)
                    .into_iter()
                    .map(Snap::from_program)
                    .collect()
            })
            .collect();
        let recording: Vec<bool> = rows
            .iter()
            .map(|c| self.dvr.is_recording(&c.guide_number))
            .collect();
        ui.scope(|ui| {
            ui.set_max_width(content_w);
            guide_ruler(ui, win_start, win_end, now_unix);
        });
        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt("guide-grid")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, c) in rows.iter().enumerate() {
                    let hits = draw_guide_row(
                        ui,
                        &GuideDraw {
                            channel: c,
                            selected: self.selected.as_deref() == Some(c.guide_number.as_str()),
                            recording: recording[index],
                            cells: &cells[index],
                            win_start,
                            win_end,
                            now_unix,
                            scroll,
                        },
                    );
                    if let Some(a) = row_action(c, hits) {
                        action.get_or_insert(a);
                    }
                }
            });
        if let Some(a) = action {
            self.apply_row_action(&ctx, a);
        }
    }

    fn video_area(&mut self, ui: &mut egui::Ui) {
        if self.playback.is_active() {
            self.playback.ui(ui, Instant::now());
            self.entry_overlay(ui);
            return;
        }
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
        let now = Instant::now();
        let mut lines = Vec::new();
        if let Some(c) = self.selected.as_deref().and_then(|n| self.list.get(n)) {
            lines.push((format!("{}  {}", c.guide_number, c.guide_name), 26.0, true));
            lines.push((
                "Press Enter or double-click a channel to watch".to_string(),
                14.0,
                false,
            ));
        }
        if self.entry.is_active(now) {
            lines.insert(0, (format!("{}_", self.entry.text(now)), 40.0, true));
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        let mut y = rect.center().y - 30.0;
        for (text, size, strong) in lines {
            let color = if strong {
                Color32::WHITE
            } else {
                Color32::from_gray(150)
            };
            let g = ui
                .painter()
                .layout_no_wrap(text, egui::FontId::proportional(size), color);
            ui.painter().galley(
                egui::pos2(rect.center().x - g.size().x / 2.0, y),
                g.clone(),
                color,
            );
            y += g.size().y + 8.0;
        }
    }

    /// Digits being typed, big, over the picture.
    fn entry_overlay(&mut self, ui: &mut egui::Ui) {
        let now = Instant::now();
        if !self.entry.is_active(now) {
            return;
        }
        let text = format!("{}_", self.entry.text(now));
        let rect = ui.max_rect();
        let g = ui
            .painter()
            .layout_no_wrap(text, egui::FontId::proportional(40.0), Color32::WHITE);
        let at = rect.right_top() + vec2(-g.size().x - 40.0, 30.0);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(at, g.size()).expand(10.0),
            6.0,
            Color32::from_black_alpha(170),
        );
        ui.painter().galley(at, g, Color32::WHITE);
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }

    fn about(&mut self, ctx: &egui::Context) {
        let mut open = self.about_open;
        egui::Window::new("About tvtunerlink")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(RichText::new(format!("tvtunerlink {}", env!("CARGO_PKG_VERSION"))).strong());
                ui.label("Watch live TV from an HDHomeRun tuner.");
                ui.add_space(6.0);
                ui.label(
                    "tvtunerlink is an independent, unofficial project. It is not affiliated \
                     with, endorsed by or supported by SiliconDust. HDHomeRun is a trademark \
                     of SiliconDust USA, Inc., used here only to describe compatibility.",
                );
                ui.add_space(6.0);
                ui.label("License: GNU AGPL-3.0-or-later. Bundled FFmpeg: LGPL-2.1-or-later (see NOTICE.md).");
                if let Some(dir) = crate::logfile::dir() {
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("Logs: {}", dir.display())).small().weak());
                    ui.label(
                        RichText::new("Logs contain your tuner's address; check before sharing them.")
                            .small()
                            .weak(),
                    );
                }
            });
        self.about_open = open;
    }

    fn draw_toast(&mut self, ctx: &egui::Context) {
        if self
            .toast
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.until)
        {
            self.toast = None;
        }
        if let Some(t) = &self.toast {
            egui::Area::new(egui::Id::unique("toast"))
                // Above the two rows of controls, so it never covers a button.
                .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -TOAST_LIFT))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.add(egui::Label::new(&t.text).wrap_mode(egui::TextWrapMode::Extend))
                    });
                });
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    /// State for the screenshot sidecar (`--screenshot X.ppm` also writes `X.json`).
    fn shot_state(&self) -> serde_json::Value {
        let now = Instant::now();
        let mut v = if self.playback.is_active() {
            self.playback.shot_fields(now)
        } else {
            serde_json::json!({})
        };
        let state = if self.connect.is_some() {
            "connect"
        } else if self.playback.is_active() {
            self.playback.state_name(now)
        } else {
            "list"
        };
        let m = v.as_object_mut().expect("object");
        m.insert("state".into(), state.into());
        m.insert("channels".into(), self.list.visible_len().into());
        m.insert("channels_total".into(), self.list.len_all().into());
        m.insert(
            "lineup".into(),
            self.list
                .visible()
                .map(|c| c.guide_number.clone())
                .collect::<Vec<_>>()
                .into(),
        );
        m.insert("selected".into(), self.selected.clone().into());
        if let Some(t) = self.playback.transport().filter(|t| t.is_file) {
            m.insert("file_pos".into(), t.position.as_secs_f64().into());
            m.insert("file_len".into(), t.length.map(|l| l.as_secs_f64()).into());
            m.insert("file_ended".into(), t.ended.into());
        }
        if let serde_json::Value::Object(scan) = self.scan.shot_fields() {
            m.extend(scan);
        }
        v
    }

    /// `--screenshot`: grab the window once the time is up, then close.
    fn maybe_screenshot(&mut self, ctx: &egui::Context) {
        let Some(s) = &mut self.screenshot else {
            return;
        };
        if s.requested {
            return;
        }
        let now = Instant::now();
        if now < s.at {
            ctx.request_repaint_after(s.at - now);
            return;
        }
        s.requested = true;
        let path = s.path.clone();
        let state = self.shot_state();
        let c = ctx.clone();
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
            egui::ScreenshotCallback::new(move |img| {
                let json = path.with_extension("json");
                let r = save_ppm(&path, &img).and_then(|()| {
                    std::fs::write(&json, serde_json::to_vec_pretty(&state).unwrap_or_default())
                });
                match r {
                    Ok(()) => eprintln!(
                        "screenshot saved to {} (+ {})",
                        path.display(),
                        json.display()
                    ),
                    Err(e) => eprintln!("screenshot failed: {e}"),
                }
                c.send_viewport_cmd(egui::ViewportCommand::Close);
            }),
        ));
    }
}

/// The tuner's answer to a star change: on failure, revert the optimistic star and
/// return the message to show.
fn favorite_answer(
    list: &mut ChannelList,
    number: &str,
    on: bool,
    answer: Result<(), device::Error>,
) -> Option<String> {
    let e = answer.err()?;
    list.set_favorite(number, !on);
    Some(format!("Couldn't change the favorite on the tuner: {e}"))
}

/// The video codec, spelled for people. Shown when hovering a channel row.
fn codec(c: &Channel) -> Option<String> {
    c.video_codec.as_deref().map(|v| match v {
        "MPEG2" => "MPEG-2".to_string(),
        "H264" => "H.264".to_string(),
        other => other.to_string(),
    })
}

/// Small badges after a channel's name: HD, and DRM for a channel that won't play.
fn tags(c: &Channel) -> Vec<String> {
    let mut t = Vec::new();
    if c.is_hd() {
        t.push("HD".into());
    }
    if c.is_drm() {
        t.push("DRM".into());
    }
    t
}

struct Snap {
    title: String,
    start: i64,
    stop: i64,
}

impl Snap {
    fn from_program(p: &device::Program) -> Self {
        Self {
            title: p.title.clone(),
            start: p.start,
            stop: p.stop,
        }
    }
}

struct ChannelDraw<'a> {
    channel: &'a Channel,
    selected: bool,
    recording: bool,
    compact_title: &'a str,
    scroll: bool,
}

struct GuideDraw<'a> {
    channel: &'a Channel,
    selected: bool,
    recording: bool,
    cells: &'a [Snap],
    win_start: i64,
    win_end: i64,
    now_unix: i64,
    scroll: bool,
}

struct RowHits {
    star: bool,
    clicked: bool,
    double: bool,
    schedule: Option<(String, i64, i64, bool)>,
}

/// What a click on a channel row (list or guide) asks for.
enum RowAction {
    Star(String),
    Schedule {
        number: String,
        title: String,
        start: i64,
        stop: i64,
        weekly: bool,
    },
    Play(String),
    Select(String),
}

/// The star and a record choice win over the row behind them.
fn row_action(c: &Channel, hits: RowHits) -> Option<RowAction> {
    let n = c.guide_number.clone();
    if hits.star {
        Some(RowAction::Star(n))
    } else if let Some((title, start, stop, weekly)) = hits.schedule {
        Some(RowAction::Schedule {
            number: n,
            title,
            start,
            stop,
            weekly,
        })
    } else if hits.double {
        Some(RowAction::Play(n))
    } else if hits.clicked {
        Some(RowAction::Select(n))
    } else {
        None
    }
}

/// The guide's time window for a timeline this wide: from the start of the current
/// half hour, as many half hours as fit.
fn guide_window(now: i64, timeline_w: f32) -> (i64, i64) {
    let start = now - now.rem_euclid(GUIDE_STEP);
    let steps =
        ((timeline_w / GUIDE_HALF_HOUR_W).floor() as i64).clamp(GUIDE_MIN_STEPS, GUIDE_MAX_STEPS);
    (start, start + steps * GUIDE_STEP)
}

/// While a recording plays, the live badge's place offers the way back to live TV.
fn back_to_live_pill(ui: &mut egui::Ui, tip: &str) -> egui::Response {
    let visuals = ui.visuals().clone();
    let galley = ui.painter().layout_no_wrap(
        "Back to live".to_string(),
        FontId::proportional(12.0),
        visuals.strong_text_color(),
    );
    let w = (10.0 + 8.0 + 6.0 + galley.size().x + 10.0).max(LIVE_PILL_W);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, icons::HIT), Sense::click());
    let pill = Rect::from_center_size(rect.center(), vec2(w, 24.0));
    let fill = if resp.hovered() {
        visuals.widgets.hovered.bg_fill
    } else {
        visuals.widgets.inactive.bg_fill
    };
    ui.painter().rect_filled(pill, CornerRadius::same(12), fill);
    let dot = pos2(pill.left() + 14.0, pill.center().y);
    ui.painter()
        .circle_stroke(dot, 4.0, Stroke::new(1.5, icons::REC));
    ui.painter().galley(
        pos2(dot.x + 10.0, pill.center().y - galley.size().y / 2.0),
        galley,
        visuals.strong_text_color(),
    );
    resp.on_hover_text(tip)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Within the last tenth of a recording, at most its last two minutes: that's
/// watched, and the next play starts over instead of resuming at the credits.
fn near_end(pos: Duration, length: Duration) -> bool {
    if length.is_zero() {
        return false;
    }
    let tail = (length / 10).min(Duration::from_secs(120));
    pos >= length - tail
}

/// A thin divider between groups of controls.
fn group_gap(ui: &mut egui::Ui) {
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);
}

/// Live status and the way back to it. Solid red "LIVE" while you're at live; when
/// behind, it shows how far and a click jumps to live. Dim when nothing live plays.
fn live_pill(ui: &mut egui::Ui, t: Option<&crate::playback::Transport>) -> egui::Response {
    let live_tv = t.is_some_and(|t| t.can_seek && !t.is_file);
    let behind = t.map(|t| t.behind).unwrap_or_default();
    let at_live = t.is_some_and(|t| t.at_live) || behind < Duration::from_millis(400);
    let (label, tip) = if !live_tv {
        ("LIVE".to_string(), "Live TV controls".to_string())
    } else if at_live {
        ("LIVE".to_string(), "You're watching live".to_string())
    } else {
        (
            format!("−{}  Go live", dvr::format_behind(behind)),
            format!(
                "Behind {}. Click to jump to live.",
                dvr::format_behind(behind)
            ),
        )
    };
    let clickable = live_tv && !at_live;
    let visuals = ui.visuals().clone();
    let text_color = if !live_tv {
        visuals.weak_text_color()
    } else if at_live {
        Color32::WHITE
    } else {
        visuals.strong_text_color()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label, FontId::proportional(12.0), text_color);
    let dot_r = 4.0;
    // Fixed width, wide enough for "−29:59  Go live", so the controls after it never
    // shift when live turns into behind.
    let w = (10.0 + dot_r * 2.0 + 6.0 + galley.size().x + 10.0).max(LIVE_PILL_W);
    let (rect, resp) = ui.allocate_exact_size(
        vec2(w, icons::HIT),
        if clickable {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let pill = Rect::from_center_size(rect.center(), vec2(w, 24.0));
    let radius = CornerRadius::same(12);
    let dot_at = pos2(pill.left() + 10.0 + dot_r, pill.center().y);
    if !live_tv {
        ui.painter().rect_stroke(
            pill,
            radius,
            Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color),
            egui::StrokeKind::Inside,
        );
        ui.painter()
            .circle_filled(dot_at, dot_r, visuals.weak_text_color());
    } else if at_live {
        ui.painter()
            .rect_filled(pill, radius, Color32::from_rgb(190, 36, 36));
        ui.painter().circle_filled(dot_at, dot_r, Color32::WHITE);
    } else {
        let fill = if resp.hovered() {
            visuals.widgets.hovered.bg_fill
        } else {
            visuals.widgets.inactive.bg_fill
        };
        ui.painter().rect_filled(pill, radius, fill);
        ui.painter()
            .circle_stroke(dot_at, dot_r, Stroke::new(1.5, icons::REC));
    }
    ui.painter().galley(
        pos2(
            dot_at.x + dot_r + 6.0,
            pill.center().y - galley.size().y / 2.0,
        ),
        galley,
        text_color,
    );
    if clickable {
        resp.on_hover_text(tip)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp.on_hover_text(tip)
    }
}

fn draw_channel_row(ui: &mut egui::Ui, row: &ChannelDraw<'_>) -> RowHits {
    let c = row.channel;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), LIST_ROW), Sense::click());
    paint_row_bg(ui, rect, row.selected, resp.hovered());
    let mut hits = RowHits {
        star: false,
        clicked: false,
        double: false,
        schedule: None,
    };
    name_column(
        ui,
        Rect::from_min_max(rect.min, rect.max),
        c,
        row.recording,
        row.compact_title,
        true,
        &mut hits,
    );
    finish_row(resp, c, row.selected, row.scroll, &mut hits);
    hits
}

fn draw_guide_row(ui: &mut egui::Ui, row: &GuideDraw<'_>) -> RowHits {
    let c = row.channel;
    let (rect, resp) =
        ui.allocate_exact_size(vec2(ui.available_width(), GUIDE_LIST_ROW), Sense::click());
    paint_row_bg(ui, rect, row.selected, resp.hovered());
    let mut hits = RowHits {
        star: false,
        clicked: false,
        double: false,
        schedule: None,
    };
    let name = Rect::from_min_size(rect.min, vec2(GUIDE_NAME_W, rect.height()));
    name_column(ui, name, c, row.recording, &c.guide_name, false, &mut hits);
    let timeline = Rect::from_min_max(pos2(rect.min.x + GUIDE_NAME_W, rect.min.y), rect.max);
    paint_blocks(ui, timeline, c, row, &mut hits);
    finish_row(resp, c, row.selected, row.scroll, &mut hits);
    hits
}

fn paint_row_bg(ui: &egui::Ui, rect: Rect, selected: bool, hovered: bool) {
    let visuals = ui.visuals();
    if selected {
        ui.painter()
            .rect_filled(rect, 4.0, visuals.selection.bg_fill);
    } else if hovered {
        ui.painter()
            .rect_filled(rect, 4.0, visuals.widgets.hovered.weak_bg_fill);
    }
}

fn name_column(
    ui: &mut egui::Ui,
    rect: Rect,
    c: &Channel,
    recording: bool,
    title: &str,
    show_tags: bool,
    hits: &mut RowHits,
) {
    let drm = c.is_drm();
    let text_color = if drm {
        ui.visuals().weak_text_color()
    } else {
        ui.visuals().strong_text_color()
    };
    let mut line = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(vec2(4.0, 2.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    line.add_sized(
        [44.0, 22.0],
        egui::Label::new(RichText::new(&c.guide_number).monospace().color(text_color))
            .selectable(false),
    );
    if recording {
        let (dot, dot_resp) = line.allocate_exact_size(vec2(12.0, 22.0), Sense::hover());
        line.painter().circle_filled(dot.center(), 4.0, icons::REC);
        dot_resp.on_hover_text("Recording");
    }
    line.with_layout(Layout::right_to_left(Align::Center), |line| {
        let fav = c.is_favorite();
        let star_text = RichText::new(if fav { "★" } else { "☆" }).color(if fav {
            Color32::from_rgb(250, 200, 60)
        } else {
            line.visuals().weak_text_color()
        });
        if line
            .add(egui::Button::new(star_text).frame(false))
            .on_hover_text(if fav {
                "Remove from favorites"
            } else {
                "Add to favorites"
            })
            .clicked()
        {
            hits.star = true;
        }
        if show_tags {
            for tag in tags(c) {
                line.label(RichText::new(tag).small().weak());
            }
        }
        // The title takes what the star and badges leave, so it never runs under them.
        line.with_layout(Layout::left_to_right(Align::Center), |line| {
            line.add(
                egui::Label::new(RichText::new(title).color(text_color))
                    .selectable(false)
                    .truncate(),
            );
        });
    });
}

fn finish_row(resp: egui::Response, c: &Channel, selected: bool, scroll: bool, hits: &mut RowHits) {
    // A block that already took the click wins over the row behind it.
    if !hits.star && hits.schedule.is_none() {
        if resp.double_clicked() {
            hits.double = true;
        } else if resp.clicked() {
            hits.clicked = true;
        }
    }
    let resp = if c.is_drm() {
        resp.on_hover_text("Copy-protected: can't be played")
    } else if let Some(codec) = codec(c) {
        resp.on_hover_text(format!("{}  {}  ·  {codec}", c.guide_number, c.guide_name))
    } else {
        resp
    };
    if selected && scroll {
        resp.scroll_to_me(Some(Align::Center));
    }
}

/// Half-hour marks and the now line, sharing the guide's content width.
fn guide_ruler(ui: &mut egui::Ui, win_start: i64, win_end: i64, now: i64) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
    let timeline = Rect::from_min_max(pos2(rect.min.x + GUIDE_NAME_W, rect.min.y), rect.max);
    let span = (win_end - win_start).max(1) as f32;
    let width = timeline.width().max(1.0);
    let mut tick = win_start + (GUIDE_STEP - win_start.rem_euclid(GUIDE_STEP)) % GUIDE_STEP;
    let font = FontId::proportional(11.0);
    let color = ui.visuals().weak_text_color();
    while tick < win_end {
        let x = timeline.min.x + (tick - win_start) as f32 / span * width;
        ui.painter().text(
            pos2(x + 3.0, rect.center().y),
            Align2::LEFT_CENTER,
            dvr::format_clock(tick),
            font.clone(),
            color,
        );
        tick += GUIDE_STEP;
    }
    let nx = timeline.min.x + ((now - win_start) as f32 / span * width).clamp(0.0, width);
    ui.painter().vline(
        nx,
        rect.y_range(),
        Stroke::new(1.5, Color32::from_rgb(235, 70, 70)),
    );
}

fn paint_blocks(
    ui: &mut egui::Ui,
    timeline: Rect,
    c: &Channel,
    row: &GuideDraw<'_>,
    hits: &mut RowHits,
) {
    let span = (row.win_end - row.win_start).max(1) as f32;
    let width = timeline.width().max(1.0);
    if row.cells.is_empty() {
        ui.painter().text(
            timeline.left_center() + vec2(8.0, 0.0),
            Align2::LEFT_CENTER,
            "The guide has nothing for this channel.",
            FontId::proportional(12.0),
            ui.visuals().weak_text_color(),
        );
    }
    for cell in row.cells {
        let x0 = ((cell.start.max(row.win_start) - row.win_start) as f32 / span * width)
            .clamp(0.0, width);
        let x1 =
            ((cell.stop.min(row.win_end) - row.win_start) as f32 / span * width).clamp(0.0, width);
        if x1 - x0 < 6.0 {
            continue;
        }
        let block = Rect::from_min_max(
            pos2(timeline.min.x + x0 + 1.0, timeline.min.y + 4.0),
            pos2(timeline.min.x + x1 - 1.0, timeline.max.y - 4.0),
        );
        let id = ui.scope_id().with(("gcell", &c.guide_number, cell.start));
        let resp = ui.interact(block, id, Sense::click());
        let on_now = cell.start <= row.now_unix && row.now_unix < cell.stop;
        let fill = if resp.hovered() {
            Color32::from_rgb(62, 104, 160)
        } else if on_now {
            Color32::from_rgb(48, 86, 140)
        } else {
            Color32::from_rgb(36, 64, 102)
        };
        ui.painter().rect_filled(block, CornerRadius::same(3), fill);
        let title = ui.painter().layout_no_wrap(
            cell.title.clone(),
            FontId::proportional(12.0),
            Color32::WHITE,
        );
        ui.painter().with_clip_rect(block.shrink(4.0)).galley(
            block.left_center() - vec2(0.0, title.size().y / 2.0) + vec2(4.0, 0.0),
            title,
            Color32::WHITE,
        );
        resp.clone().on_hover_text(format!(
            "{}\n{} – {}\nDouble-click to watch · right-click to record",
            cell.title,
            dvr::format_clock(cell.start),
            dvr::format_clock(cell.stop)
        ));
        let mut weekly = None;
        resp.context_menu(|ui| {
            if ui.button("Record").clicked() {
                weekly = Some(false);
                ui.close();
            }
            if ui.button("Record every week").clicked() {
                weekly = Some(true);
                ui.close();
            }
        });
        if let Some(weekly) = weekly {
            hits.schedule = Some((cell.title.clone(), cell.start, cell.stop, weekly));
        } else if resp.double_clicked() {
            hits.double = true;
        } else if resp.clicked() {
            hits.clicked = true;
        }
    }
    let nx =
        timeline.min.x + ((row.now_unix - row.win_start) as f32 / span * width).clamp(0.0, width);
    ui.painter().vline(
        nx,
        timeline.shrink2(vec2(0.0, 2.0)).y_range(),
        Stroke::new(1.5, Color32::from_rgb(235, 70, 70)),
    );
}

fn rec_state(state: device::RecState) -> (&'static str, Color32) {
    use device::RecState::*;
    match state {
        Scheduled => ("Scheduled", Color32::from_gray(170)),
        Recording => ("Recording", icons::REC),
        Done => ("Done", Color32::from_rgb(110, 190, 120)),
        Missed => ("Missed", Color32::from_rgb(230, 170, 50)),
        Failed => ("Failed", Color32::from_rgb(235, 110, 100)),
    }
}

/// What a button in the recordings table asks for.
enum RecAction {
    /// Play recording `id` from `at` (its resume point, or the start).
    Play {
        id: u64,
        at: Duration,
    },
    Stop(u64),
    Cancel(u64),
    Delete(u64),
}

/// How long a row is: the real length once indexed; while recording, so far;
/// before, the scheduled window.
fn rec_length(r: &device::Recording, now: i64) -> Option<Duration> {
    use device::RecState::*;
    match r.state {
        Recording => Some(Duration::from_secs((now - r.start).max(0) as u64)),
        Scheduled => Some(Duration::from_secs((r.end - r.start).max(0) as u64)),
        _ => r.duration_secs.map(Duration::from_secs),
    }
}

/// A thin bar under a finished recording: how much of it was watched.
fn watched_bar(ui: &mut egui::Ui, frac: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(64.0, 4.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(2), Color32::from_gray(60));
    if frac > 0.0 {
        let mut done = rect;
        done.set_width(rect.width() * frac.clamp(0.0, 1.0));
        ui.painter()
            .rect_filled(done, CornerRadius::same(2), Color32::from_rgb(70, 130, 210));
    }
}

/// Recordings in three groups: recording now, upcoming (soonest first), and
/// finished (newest first). Each row has the buttons for its state. `playing` is
/// the recording on screen, marked in its row.
fn recordings_table(
    ui: &mut egui::Ui,
    slots: &[device::Recording],
    playing: Option<u64>,
) -> Option<RecAction> {
    use device::RecState;
    if slots.is_empty() {
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Nothing scheduled. Press Record while watching, or right-click a program \
                 in the Guide.",
            )
            .weak(),
        );
        return None;
    }
    let now = crate::ingest::unix_now();
    let mut live: Vec<&device::Recording> = slots
        .iter()
        .filter(|s| s.state == RecState::Recording)
        .collect();
    live.sort_by_key(|s| s.start);
    let mut upcoming: Vec<&device::Recording> = slots
        .iter()
        .filter(|s| s.state == RecState::Scheduled)
        .collect();
    upcoming.sort_by_key(|s| s.start);
    let mut finished: Vec<&device::Recording> = slots.iter().filter(|s| !s.is_open()).collect();
    finished.sort_by_key(|s| std::cmp::Reverse(s.start));
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt("recordings")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("recordings-grid")
                .num_columns(7)
                .spacing(vec2(18.0, 8.0))
                .min_col_width(0.0)
                .show(ui, |ui| {
                    for (heading, rows) in [
                        ("Recording now", &live),
                        ("Upcoming", &upcoming),
                        ("Finished", &finished),
                    ] {
                        if rows.is_empty() {
                            continue;
                        }
                        ui.label(RichText::new(heading).strong().size(13.0));
                        ui.end_row();
                        for r in rows.iter() {
                            if let Some(a) = recording_row(ui, r, now, playing == Some(r.id)) {
                                action = Some(a);
                            }
                            ui.end_row();
                        }
                    }
                });
        });
    action
}

/// One row: channel, title, when, length, size, status, buttons.
fn recording_row(
    ui: &mut egui::Ui,
    r: &device::Recording,
    now: i64,
    playing: bool,
) -> Option<RecAction> {
    use device::RecState;
    let mut action = None;
    let channel = if r.channel_name.is_empty() {
        r.guide_number.clone()
    } else {
        format!("{}  {}", r.guide_number, r.channel_name)
    };
    ui.label(RichText::new(channel).monospace().weak());
    ui.horizontal(|ui| {
        if playing {
            ui.label(RichText::new("▶").color(Color32::from_rgb(110, 170, 240)))
                .on_hover_text("Playing");
        }
        // Grid columns size to their content; a truncating label would shrink to "…".
        ui.add(
            egui::Label::new(RichText::new(&r.title).strong())
                .wrap_mode(egui::TextWrapMode::Extend)
                .selectable(false),
        );
    });
    ui.label(format!(
        "{} – {}",
        dvr::format_when(r.start),
        dvr::format_clock(r.end)
    ))
    .on_hover_text("Includes the 30 s before and 2 min after the listing");
    let length = rec_length(r, now);
    ui.label(match length {
        Some(d) if r.state == RecState::Recording => format!("{} so far", dvr::format_length(d)),
        Some(d) => dvr::format_length(d),
        None if r.path.is_some() => "…".into(),
        None => "—".into(),
    });
    let size = match r.state {
        RecState::Recording => r
            .path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len()),
        _ => r.size_bytes,
    };
    ui.label(size.map(dvr::format_size).unwrap_or_else(|| "—".into()));

    // Status: the state, and for a finished recording how much was watched.
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        let (state, color) = rec_state(r.state);
        let resume = Duration::from_secs(r.resume_secs);
        let watched_frac = match length {
            _ if r.watched => 1.0,
            Some(l) if !l.is_zero() => resume.as_secs_f32() / l.as_secs_f32(),
            _ => 0.0,
        };
        let (text, color) = match r.state {
            _ if playing => ("Playing".to_string(), Color32::from_rgb(110, 170, 240)),
            RecState::Done | RecState::Missed if r.watched => ("Watched".to_string(), color),
            RecState::Done | RecState::Missed if r.resume_secs > 0 => {
                (format!("Stopped at {}", dvr::format_length(resume)), color)
            }
            RecState::Done => ("New".to_string(), Color32::from_rgb(110, 170, 240)),
            _ => (state.to_string(), color),
        };
        let label = ui.add(
            egui::Label::new(RichText::new(text).color(color))
                .wrap_mode(egui::TextWrapMode::Extend)
                .selectable(false),
        );
        if let Some(err) = &r.error {
            label.on_hover_text(err);
        }
        if matches!(r.state, RecState::Done | RecState::Missed) && r.path.is_some() {
            watched_bar(ui, watched_frac);
        }
    });

    ui.horizontal(|ui| match r.state {
        RecState::Recording => {
            if ui
                .button("■ Stop")
                .on_hover_text("Stop now and keep what's saved so far")
                .clicked()
            {
                action = Some(RecAction::Stop(r.id));
            }
        }
        RecState::Scheduled => {
            if ui
                .button("Cancel")
                .on_hover_text("Remove it from the schedule")
                .clicked()
            {
                action = Some(RecAction::Cancel(r.id));
            }
        }
        RecState::Done | RecState::Missed | RecState::Failed => {
            if r.path.is_some() && r.state != RecState::Failed {
                let resume = Duration::from_secs(r.resume_secs);
                if r.resume_secs > 0 && !r.watched {
                    if ui
                        .button(format!("▶ Resume {}", dvr::format_length(resume)))
                        .clicked()
                    {
                        action = Some(RecAction::Play {
                            id: r.id,
                            at: resume,
                        });
                    }
                    if ui.button("Start over").clicked() {
                        action = Some(RecAction::Play {
                            id: r.id,
                            at: Duration::ZERO,
                        });
                    }
                } else if ui.button("▶ Play").clicked() {
                    action = Some(RecAction::Play {
                        id: r.id,
                        at: Duration::ZERO,
                    });
                }
            }
            if ui
                .button("Delete")
                .on_hover_text("Delete this recording from disk")
                .clicked()
            {
                action = Some(RecAction::Delete(r.id));
            }
        }
    });
    action
}

/// The bar across the top of the controls while a recording plays: the whole
/// recording, the part played, and the playhead. Click or drag anywhere to seek.
/// Returns where to seek to.
fn file_block(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    t: &crate::playback::Transport,
    title: &str,
    scrub: &mut Option<f32>,
) -> Option<Duration> {
    let (block, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(block, CornerRadius::same(3), Color32::from_rgb(48, 50, 56));
    let weak = ui.visuals().weak_text_color();
    let Some(len) = t.length.filter(|l| !l.is_zero()) else {
        painter.text(
            block.center(),
            Align2::CENTER_CENTER,
            format!("{title}  ·  Indexing…"),
            FontId::proportional(12.0),
            weak,
        );
        ui.ctx().request_repaint_after(Duration::from_millis(250));
        return None;
    };
    let len_s = len.as_secs_f32().max(0.001);
    let shown = match *scrub {
        Some(f) => len.mul_f32(f),
        None => t.position.min(len),
    };
    let frac = (shown.as_secs_f32() / len_s).clamp(0.0, 1.0);
    let x = block.left() + block.width() * frac;
    painter.rect_filled(
        Rect::from_min_max(block.min, pos2(x.max(block.left() + 2.0), block.bottom())),
        CornerRadius::same(3),
        Color32::from_rgb(48, 86, 140),
    );
    let clock = FontId::proportional(11.0);
    let y = block.center().y;
    let left = painter.layout_no_wrap(dvr::format_length(shown), clock.clone(), Color32::WHITE);
    let right = painter.layout_no_wrap(dvr::format_length(len), clock, weak);
    let (lw, rw) = (left.size().x, right.size().x);
    painter.galley(
        pos2(block.left() + 6.0, y - left.size().y / 2.0),
        left,
        Color32::WHITE,
    );
    painter.galley(
        pos2(block.right() - 6.0 - rw, y - right.size().y / 2.0),
        right,
        weak,
    );
    let note = if t.ended {
        Some(("Finished", Color32::from_rgb(110, 190, 120)))
    } else if t.paused {
        Some(("Paused", Color32::from_rgb(230, 170, 50)))
    } else {
        None
    };
    let mut text_left = block.left() + 6.0 + lw + 10.0;
    let text_right = block.right() - 6.0 - rw - 10.0;
    if let Some((n, c)) = note {
        let g = painter.layout_no_wrap(n.to_string(), FontId::proportional(12.0), c);
        if text_left + g.size().x < text_right {
            let w = g.size().x;
            painter.galley(pos2(text_left, y - g.size().y / 2.0), g, c);
            text_left += w + 8.0;
        }
    }
    if text_right - text_left > 12.0 {
        let g = painter.layout_no_wrap(
            title.to_string(),
            FontId::proportional(12.0),
            Color32::WHITE,
        );
        painter
            .with_clip_rect(Rect::from_min_max(
                pos2(text_left, block.top()),
                pos2(text_right, block.bottom()),
            ))
            .galley(pos2(text_left, y - g.size().y / 2.0), g, Color32::WHITE);
    }
    painter.vline(
        x.clamp(block.left() + 1.0, block.right() - 1.0),
        block.y_range(),
        Stroke::new(1.5, Color32::from_rgb(235, 70, 70)),
    );
    let resp = ui
        .interact(
            block,
            ui.scope_id().with("file-block"),
            Sense::click_and_drag(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let at_pointer =
        |p: egui::Pos2| ((p.x - block.left()) / block.width().max(1.0)).clamp(0.0, 1.0);
    let mut seek = None;
    if resp.dragged() {
        if let Some(p) = resp.interact_pointer_pos() {
            *scrub = Some(at_pointer(p));
        }
    } else if resp.drag_stopped() || resp.clicked() {
        let f = scrub
            .take()
            .or_else(|| resp.interact_pointer_pos().map(at_pointer));
        seek = f.map(|f| len.mul_f32(f));
    } else {
        *scrub = None;
    }
    if let Some(p) = resp.hover_pos() {
        resp.on_hover_text_at_pointer(format!(
            "Go to {}",
            dvr::format_length(len.mul_f32(at_pointer(p)))
        ));
    }
    ui.ctx().request_repaint_after(Duration::from_millis(250));
    seek
}

/// One programme, drawn like a guide block. Gray is outside the rewind buffer.
/// Returns how far behind to seek, and only for a click inside the blue.
struct ProgramMark {
    title: String,
    start: i64,
    stop: i64,
}

/// Where the blue interval and the playhead sit on one programme.
struct ShowSpan {
    start: i64,
    stop: i64,
    watch_start: i64,
    watch_end: i64,
    playhead: i64,
}

fn program_block(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    transport: Option<&crate::playback::Transport>,
    show: Option<&ProgramMark>,
    scrub: &mut Option<f32>,
) -> Option<Duration> {
    let (block, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    ui.painter()
        .rect_filled(block, CornerRadius::same(3), Color32::from_rgb(48, 50, 56));
    let t = transport?;
    if t.is_file || !t.can_seek {
        ui.painter().text(
            block.center(),
            Align2::CENTER_CENTER,
            if t.paused { "Paused" } else { "Playing" },
            FontId::proportional(12.0),
            ui.visuals().weak_text_color(),
        );
        return None;
    }
    let Some(show) = show else {
        ui.painter().text(
            block.center(),
            Align2::CENTER_CENTER,
            "The guide has nothing for this channel.",
            FontId::proportional(12.0),
            ui.visuals().weak_text_color(),
        );
        return None;
    };
    let now = crate::ingest::unix_now();
    let span = show_span(show.start, show.stop, now, t.buffered, t.behind, t.at_live);
    let x0 = x_on(&block, &span, span.watch_start);
    let x1 = x_on(&block, &span, span.watch_end).max(x0 + 2.0);
    ui.painter().rect_filled(
        Rect::from_min_max(
            pos2(x0, block.top()),
            pos2(x1.min(block.right()), block.bottom()),
        ),
        CornerRadius::same(3),
        Color32::from_rgb(48, 86, 140),
    );
    paint_show_label(ui, block, show, &span, block_note(t));
    let shown = scrub.map(|f| unix_at(&span, f)).unwrap_or(span.playhead);
    ui.painter().vline(
        x_on(&block, &span, shown).clamp(block.left() + 1.0, block.right() - 1.0),
        block.y_range(),
        Stroke::new(1.5, Color32::from_rgb(235, 70, 70)),
    );
    let resp = ui.interact(
        block,
        ui.scope_id().with("program-block"),
        Sense::click_and_drag(),
    );
    let pointer = resp
        .interact_pointer_pos()
        .map(|p| ((p.x - block.min.x) / block.width().max(1.0)).clamp(0.0, 1.0));
    let mut seek = None;
    if resp.dragged() {
        if let Some(f) = pointer {
            let at = unix_at(&span, f);
            if (span.watch_start..=span.watch_end).contains(&at) || scrub.is_some() {
                let at = at.clamp(span.watch_start, span.watch_end);
                *scrub = Some(frac_at(&span, at));
            }
        }
    } else if resp.drag_stopped() {
        if let Some(f) = scrub.take() {
            seek = seek_at(&span, unix_at(&span, f), now);
        } else if resp.clicked()
            && let Some(f) = pointer
        {
            seek = seek_at(&span, unix_at(&span, f), now);
        }
    } else if resp.clicked()
        && let Some(f) = pointer
    {
        seek = seek_at(&span, unix_at(&span, f), now);
        *scrub = None;
    } else {
        *scrub = None;
    }
    let behind = match *scrub {
        Some(f) => Duration::from_secs(now.saturating_sub(unix_at(&span, f)) as u64),
        None if t.at_live => Duration::ZERO,
        None => t.behind,
    };
    let hover = if behind < Duration::from_millis(400) {
        "Live".to_string()
    } else {
        format!("Behind {}", dvr::format_behind(behind))
    };
    resp.on_hover_text(hover);
    ui.ctx().request_repaint_after(Duration::from_secs(1));
    seek
}

fn paint_show_label(
    ui: &egui::Ui,
    block: Rect,
    show: &ProgramMark,
    span: &ShowSpan,
    note: Option<(&str, Color32)>,
) {
    let weak = ui.visuals().weak_text_color();
    let clock = FontId::proportional(11.0);
    let start = ui
        .painter()
        .layout_no_wrap(dvr::format_clock(span.start), clock.clone(), weak);
    let end = ui
        .painter()
        .layout_no_wrap(dvr::format_clock(span.stop), clock, weak);
    let y = block.center().y;
    let start_w = start.size().x;
    let end_w = end.size().x;
    ui.painter().galley(
        pos2(block.left() + 6.0, y - start.size().y / 2.0),
        start,
        weak,
    );
    ui.painter().galley(
        pos2(block.right() - 6.0 - end_w, y - end.size().y / 2.0),
        end,
        weak,
    );
    let mut left = block.left() + 6.0 + start_w + 8.0;
    let right = block.right() - 6.0 - end_w - 8.0;
    if let Some((text, color)) = note {
        let g = ui
            .painter()
            .layout_no_wrap(text.to_string(), FontId::proportional(12.0), color);
        if left + g.size().x < right {
            let w = g.size().x;
            ui.painter()
                .galley(pos2(left, y - g.size().y / 2.0), g, color);
            left += w + 8.0;
        }
    }
    if right - left < 12.0 {
        return;
    }
    let title = ui.painter().layout_no_wrap(
        show.title.clone(),
        FontId::proportional(12.0),
        Color32::WHITE,
    );
    let clip = Rect::from_min_max(pos2(left, block.top()), pos2(right, block.bottom()));
    ui.painter().with_clip_rect(clip).galley(
        pos2(left, y - title.size().y / 2.0),
        title,
        Color32::WHITE,
    );
}

fn block_note(t: &crate::playback::Transport) -> Option<(&'static str, Color32)> {
    if t.disk_low {
        Some(("Disk almost full", Color32::from_rgb(220, 90, 70)))
    } else if t.full {
        Some(("Buffer full", Color32::from_rgb(220, 90, 70)))
    } else if t.paused {
        Some(("Paused", Color32::from_rgb(230, 170, 50)))
    } else {
        None
    }
}

fn show_span(
    start: i64,
    stop: i64,
    now: i64,
    buffered: Duration,
    behind: Duration,
    at_live: bool,
) -> ShowSpan {
    let stop = stop.max(start + 1);
    let watch_end = now.clamp(start, stop);
    let buffer_start = now.saturating_sub(buffered.as_secs() as i64);
    let watch_start = buffer_start.clamp(start, watch_end);
    let play_at = if at_live {
        watch_end
    } else {
        now.saturating_sub(behind.as_secs() as i64)
    };
    ShowSpan {
        start,
        stop,
        watch_start,
        watch_end,
        playhead: play_at.clamp(watch_start, watch_end),
    }
}

fn unix_at(span: &ShowSpan, frac: f32) -> i64 {
    let dur = (span.stop - span.start).max(1) as f32;
    span.start + (frac.clamp(0.0, 1.0) * dur).round() as i64
}

fn frac_at(span: &ShowSpan, unix: i64) -> f32 {
    let dur = (span.stop - span.start).max(1) as f32;
    ((unix - span.start) as f32 / dur).clamp(0.0, 1.0)
}

fn x_on(block: &Rect, span: &ShowSpan, unix: i64) -> f32 {
    block.min.x + block.width() * frac_at(span, unix)
}

/// `None` when `unix` is outside the blue interval.
fn seek_at(span: &ShowSpan, unix: i64, now: i64) -> Option<Duration> {
    if unix < span.watch_start || unix > span.watch_end {
        return None;
    }
    Some(Duration::from_secs(now.saturating_sub(unix) as u64))
}

impl eframe::App for App {
    /// Everything that isn't drawing: playback, the recording schedule, progress saves.
    /// eframe calls this before each `ui`, and on its own (about ten times a second)
    /// while the window is minimized or hidden, so sound keeps playing and recordings
    /// still start and finish.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.connect.is_some() {
            return;
        }
        self.poll_jobs();
        if let Some(n) = self.autoplay.take_if(|_| self.list.len_all() > 0) {
            self.play(&n);
        }
        let vol = if self.settings.muted {
            0.0
        } else {
            self.settings.volume
        };
        self.playback.audio.set_volume(vol);
        let now = Instant::now();
        self.playback.update(ctx, now);
        if self.playback.take_lineup_reload() {
            self.reload_lineup(ctx);
        }
        if !self.playback.has_pending() {
            self.stepping = false;
        }
        self.playback.set_audio_delay(self.settings.audio_delay_ms);
        for msg in self.tick_dvr(ctx) {
            self.toast(msg);
        }
        if let Some(id) = self.playback.file_needs_index()
            && let Some(ix) = self.dvr.index(id)
        {
            self.playback.attach_index(id, ix);
        }
        self.save_progress(false);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(c) = &mut self.connect {
            let done = egui::CentralPanel::default().show(ui, |ui| c.ui(ui)).inner;
            if let Some((d, info)) = done {
                self.connected(&ctx, d, info);
            }
            self.maybe_screenshot(&ctx);
            return;
        }
        self.handle_keys(&ctx);
        let now = Instant::now();
        // Full screen: only the picture, until the mouse moves.
        if ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO) {
            self.last_pointer_move = now;
        }
        let panels = !self.fullscreen
            || now.saturating_duration_since(self.last_pointer_move) < PANELS_LINGER;
        if self.fullscreen && panels {
            ctx.request_repaint_after(PANELS_LINGER);
        }
        if panels {
            egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
            egui::Panel::bottom("controls").show(ui, |ui| {
                ui.add_space(4.0);
                self.controls(ui);
                ui.add_space(4.0);
            });
            // Read once: the guide and the list both scroll to the selection.
            let scroll = std::mem::take(&mut self.scroll_to_selected);
            if let Some(which) = self.drawer {
                egui::Panel::bottom("drawer")
                    .resizable(true)
                    .default_size(320.0)
                    .min_size(160.0)
                    .max_size(900.0)
                    .show(ui, |ui| self.drawer(ui, which, scroll));
            }
            egui::Panel::left("channels")
                .resizable(true)
                .default_size(300.0)
                .min_size(220.0)
                .max_size(480.0)
                .show(ui, |ui| self.sidebar(ui, scroll));
        }
        let video = egui::CentralPanel::no_frame()
            .show(ui, |ui| {
                self.video_area(ui);
                ui.interact(ui.max_rect(), ui.scope_id().with("video"), Sense::click())
            })
            .inner;
        if video.double_clicked() && self.playback.is_active() {
            let on = !self.fullscreen;
            self.set_fullscreen(&ctx, on);
        }
        self.settings_window(&ctx);
        let mut scan_actions = self.scan.update(&ctx, now);
        scan_actions.extend(self.scan.ui(&ctx, now));
        for a in scan_actions {
            match a {
                // The scan cuts every stream; stop ours cleanly first.
                scan::Action::StopPlayback => self.playback.stop(now),
                scan::Action::ReloadLineup => {
                    self.settings.scanned = true;
                    self.scan_ask = false;
                    self.reload_lineup(&ctx);
                }
            }
        }
        self.guard_close(&ctx);
        self.quit_dialog(&ctx);
        self.delete_dialog(&ctx);
        self.scan_prompt(&ctx);
        self.about(&ctx);
        self.draw_toast(&ctx);
        self.maybe_screenshot(&ctx);
    }

    fn on_exit(&mut self) {
        self.save_progress(true);
        // A capture still running is stopped, synced, and marked done.
        self.dvr.stop_in_progress();
        // Free the tuner before the process goes.
        self.playback.stop(Instant::now());
        self.playback.audio.shutdown();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if !self.fresh {
            eframe::set_value(storage, STORAGE_KEY, &self.settings);
        }
    }
}

fn save_ppm(path: &std::path::Path, img: &egui::ColorImage) -> std::io::Result<()> {
    let [w, h] = img.size;
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.reserve(w * h * 3);
    for px in &img.pixels {
        out.extend_from_slice(&[px.r(), px.g(), px.b()]);
    }
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_star_is_reverted() {
        let mut c = Channel {
            guide_number: "7.1".into(),
            ..Default::default()
        };
        c.set_favorite(false);
        let mut list = ChannelList::new(vec![c]);
        // Optimistic star, then the tuner says 500.
        list.set_favorite("7.1", true);
        let msg = favorite_answer(
            &mut list,
            "7.1",
            true,
            Err(device::Error::Status {
                what: "the favorite change".into(),
                status: 500,
            }),
        );
        assert!(msg.unwrap().contains("500"));
        assert!(!list.get("7.1").unwrap().is_favorite());
        // Accepted: nothing to undo.
        list.set_favorite("7.1", true);
        assert!(favorite_answer(&mut list, "7.1", true, Ok(())).is_none());
        assert!(list.get("7.1").unwrap().is_favorite());
    }

    #[test]
    fn the_blue_interval_is_the_part_you_can_watch() {
        let half_hour = Duration::from_secs(30 * 60);
        // The show started an hour before the buffer.
        let early = show_span(0, 7_200, 3_600, half_hour, Duration::ZERO, true);
        assert_eq!(early.watch_start, 1_800);
        assert_eq!(early.watch_end, 3_600);
        assert_eq!(early.playhead, 3_600);
        // Ten minutes behind live, still inside the blue.
        let behind = show_span(0, 7_200, 3_600, half_hour, Duration::from_secs(600), false);
        assert_eq!(behind.playhead, 3_000);
        assert_eq!(behind.watch_start, 1_800);
        assert!(
            seek_at(&behind, 1_000, 3_600).is_none(),
            "before the buffer"
        );
        assert!(seek_at(&behind, 5_000, 3_600).is_none(), "after live");
        assert_eq!(
            seek_at(&behind, 3_000, 3_600),
            Some(Duration::from_secs(600))
        );
    }

    #[test]
    fn the_credits_count_as_watched() {
        let hour = Duration::from_secs(3600);
        assert!(!near_end(Duration::from_secs(3400), hour));
        assert!(
            near_end(Duration::from_secs(3480), hour),
            "last two minutes"
        );
        let short = Duration::from_secs(30);
        assert!(!near_end(Duration::from_secs(20), short));
        assert!(near_end(Duration::from_secs(27), short), "last tenth");
        assert!(!near_end(Duration::ZERO, Duration::ZERO));
    }

    #[test]
    fn badges_are_hd_and_drm_and_the_codec_is_spelled_out() {
        let c: Channel = serde_json::from_str(
            r#"{"GuideNumber":"2.1","GuideName":"X","VideoCodec":"MPEG2","HD":1,"DRM":1}"#,
        )
        .unwrap();
        assert_eq!(tags(&c), ["HD", "DRM"]);
        assert_eq!(codec(&c).as_deref(), Some("MPEG-2"));
    }
}
