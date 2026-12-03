//! The window: the connect screen, then the channel list beside the video area.
//!
//! Launch opens on the channel list with the last channel selected; nothing plays until
//! the user picks a channel (so no tuner is taken that another app may need).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Key, Layout, RichText, Sense, vec2};

use device::{Channel, Device, Discover};

use crate::Args;
use crate::channels::{ChannelList, NumberEntry};
use crate::connect::Connect;
use crate::dvr::{self, Dvr};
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
}

/// The audio-delay setting's range, ms.
const AUDIO_DELAY_RANGE: std::ops::RangeInclusive<i32> = -500..=500;
/// In full screen the panels come back on a mouse move, for this long.
const PANELS_LINGER: Duration = Duration::from_secs(3);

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
    guide_open: bool,
    /// Next guide "Record" is every week.
    record_weekly: bool,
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
            guide_open: false,
            record_weekly: false,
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
                    self.list.set_lineup(l);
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
            }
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

    /// The control bar under the picture.
    fn controls(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if ui.button("Stop").on_hover_text("Stop (S)").clicked() {
                self.playback.stop(now);
            }
            let transport = self.playback.transport();
            let paused = transport.as_ref().is_some_and(|t| t.paused);
            if ui
                .add_enabled(
                    transport.is_some(),
                    egui::Button::new(if paused { "Resume" } else { "Pause" }),
                )
                .on_hover_text("Space")
                .clicked()
            {
                self.playback.toggle_pause();
            }
            let can_seek = transport.as_ref().is_some_and(|t| t.can_seek);
            if ui
                .add_enabled(can_seek, egui::Button::new("−10s"))
                .on_hover_text("Left")
                .clicked()
            {
                self.playback.seek_step(-1);
            }
            if ui
                .add_enabled(can_seek, egui::Button::new("+10s"))
                .on_hover_text("Right")
                .clicked()
            {
                self.playback.seek_step(1);
            }
            if ui
                .add_enabled(can_seek, egui::Button::new("Live"))
                .clicked()
            {
                self.playback.jump_live();
            }
            if let Some(t) = &transport {
                let label = if t.disk_low {
                    "Disk almost full".to_string()
                } else if t.full {
                    "Buffer full".to_string()
                } else if t.is_file {
                    if t.paused {
                        "Paused".into()
                    } else {
                        "Playing".into()
                    }
                } else if t.paused {
                    "Paused".into()
                } else if t.at_live {
                    "Live".into()
                } else {
                    format!("−{}s", t.behind.as_secs())
                };
                ui.label(RichText::new(label).small().weak());
            }
            let playing = self.playback.live_channel().map(|c| c.guide_number.clone());
            if ui
                .add_enabled(playing.is_some(), egui::Button::new("Record"))
                .on_hover_text("Record this channel for an hour (the app has to stay open)")
                .clicked()
                && let Some(n) = playing
                && let Some(c) = self.list.get(&n).cloned()
            {
                if c.is_drm() {
                    self.toast("Copy-protected channels can't be recorded".into());
                } else {
                    match self
                        .dvr
                        .record_for(&c.guide_number, &c.guide_name, 3600, false)
                    {
                        Ok(()) => self.toast(format!("Scheduled {}", c.guide_name)),
                        Err(e) => self.toast(e),
                    }
                }
            }
            if ui
                .button("Ch −")
                .on_hover_text("Previous in the list (↑)")
                .clicked()
            {
                self.step(-1);
            }
            if ui
                .button("Ch +")
                .on_hover_text("Next in the list (↓)")
                .clicked()
            {
                self.step(1);
            }
            let back = self.previous.clone();
            if ui
                .add_enabled(back.is_some(), egui::Button::new("Back"))
                .on_hover_text(match &back {
                    Some(b) => format!("Back to {b} (Backspace)"),
                    None => "Back to the previous channel (Backspace)".into(),
                })
                .clicked()
            {
                self.previous_channel();
            }
            ui.separator();
            let mute_label = if self.settings.muted {
                "Unmute"
            } else {
                "Mute"
            };
            if ui.button(mute_label).on_hover_text("M").clicked() {
                self.settings.muted = !self.settings.muted;
            }
            let mut vol = self.settings.volume * 100.0;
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
            ui.separator();
            let (tracks, cur) = self.playback.tracks();
            let labels: Vec<String> = tracks
                .iter()
                .enumerate()
                .map(|(i, t)| crate::playback::track_label(t, i))
                .collect();
            let mut pick = None;
            ui.add_enabled_ui(labels.len() > 1, |ui| {
                egui::ComboBox::from_id_salt("audio-track")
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
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let fs = if self.fullscreen {
                    "Exit full screen"
                } else {
                    "Full screen"
                };
                if ui
                    .button(fs)
                    .on_hover_text("F, or double-click the picture")
                    .clicked()
                {
                    let on = !self.fullscreen;
                    self.set_fullscreen(&ctx, on);
                }
                if ui.button("Settings").clicked() {
                    self.settings_open = true;
                }
            });
        });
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

    fn guide_window(&mut self, ctx: &egui::Context) {
        let mut open = self.guide_open;
        let mut play: Option<(String, String)> = None;
        let mut schedule: Option<(String, String, i64, i64)> = None;
        let mut weekly = self.record_weekly;
        egui::Window::new("Guide")
            .open(&mut open)
            .default_width(420.0)
            .resizable(true)
            .show(ctx, |ui| {
                if let Some(err) = self.dvr.guide_error() {
                    ui.label(
                        RichText::new(err)
                            .small()
                            .color(Color32::from_rgb(235, 110, 100)),
                    );
                }
                ui.checkbox(&mut weekly, "Every week")
                    .on_hover_text("The next recording you add repeats seven days later");
                ui.label(RichText::new(
                    "Recordings run only while tvtunerlink is open. Quitting marks a slot missed.",
                ).small().weak());
                ui.separator();
                let selected = self.selected.clone();
                if let Some(n) = &selected {
                    ui.label(RichText::new(format!("Channel {n}")).strong());
                    let rows: Vec<(String, i64, i64, bool)> = self
                        .dvr
                        .upcoming(n)
                        .into_iter()
                        .map(|p| {
                            (
                                p.title.clone(),
                                p.start,
                                p.stop,
                                p.start <= crate::ingest::unix_now(),
                            )
                        })
                        .collect();
                    if rows.is_empty() {
                        ui.label("No listings for this channel.");
                    }
                    for (title, start, stop, now_on) in rows {
                        ui.horizontal(|ui| {
                            let when = if now_on {
                                "Now".to_string()
                            } else {
                                dvr::format_when(start)
                            };
                            ui.label(RichText::new(when).small().weak());
                            ui.label(title.clone());
                            if ui.button("Record").clicked() {
                                schedule = Some((n.clone(), title, start, stop));
                            }
                        });
                    }
                } else {
                    ui.label("Select a channel to see what's on.");
                }
                ui.separator();
                ui.label(RichText::new("Recordings").strong());
                let slots: Vec<_> = self
                    .dvr
                    .slots()
                    .iter()
                    .map(|s| {
                        (
                            s.id,
                            s.guide_number.clone(),
                            s.title.clone(),
                            s.state,
                            s.path.clone(),
                            s.start,
                            s.error.clone(),
                        )
                    })
                    .collect();
                if slots.is_empty() {
                    ui.label(RichText::new("Nothing scheduled.").weak());
                }
                for (_id, num, title, state, path, start, err) in slots {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{num}  {title}")).small());
                        ui.label(
                            RichText::new(format!("{state:?}  {}", dvr::format_when(start)))
                                .small()
                                .weak(),
                        );
                        if path.is_some()
                            && matches!(state, device::RecState::Done | device::RecState::Missed)
                            && ui.button("Play").clicked()
                        {
                            play = Some((path.clone().unwrap_or_default(), title));
                        }
                    });
                    if let Some(err) = err {
                        ui.label(RichText::new(err).small().weak());
                    }
                }
            });
        self.guide_open = open;
        self.record_weekly = weekly;
        if let Some((num, title, start, stop)) = schedule {
            match self
                .dvr
                .schedule(&num, &title, start, stop, self.record_weekly)
            {
                Ok(()) => self.toast(format!("Scheduled {title}")),
                Err(e) => self.toast(e),
            }
        }
        if let Some((path, title)) = play
            && let Err(e) =
                self.playback
                    .play_file(std::path::Path::new(&path), &title, Instant::now())
        {
            self.toast(format!("Can't play {title}: {e}"));
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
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
            });
        self.settings_open = open;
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
                if ui.button("About").clicked() {
                    self.about_open = true;
                }
                if ui
                    .button("Guide")
                    .on_hover_text("What's on, and scheduled recordings")
                    .clicked()
                {
                    self.guide_open = true;
                }
                if ui.button("Change tuner").clicked() {
                    self.change_tuner(&ctx);
                }
                let scan_label = match &self.scan.flow.stage {
                    scan::Stage::Running { progress, .. } => format!("Scanning {progress} %"),
                    _ => "Scan channels".to_string(),
                };
                if ui
                    .button(scan_label)
                    .on_hover_text(
                        "Find the channels the tuner can receive (replaces the lineup; asks first)",
                    )
                    .clicked()
                {
                    self.scan.open(&ctx);
                }
            });
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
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
        if self.lineup_job.is_some() && self.list.len_all() == 0 {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading channels…");
            });
            return;
        }
        if let Some(e) = self.lineup_error.clone() {
            ui.label(RichText::new(e).color(Color32::from_rgb(235, 110, 100)));
            if ui.button("Retry").clicked() {
                self.reload_lineup(&ctx);
            }
            return;
        }
        if self.list.len_all() == 0 {
            ui.label("The tuner has no channels. Run a channel scan from its web page first.");
            return;
        }
        if self.list.visible_len() == 0 {
            ui.label(RichText::new("No channels match.").weak());
            return;
        }
        let mut clicked: Option<String> = None;
        let mut double: Option<String> = None;
        let mut star: Option<String> = None;
        let row_h = 30.0;
        let rows: Vec<Channel> = self.list.visible().cloned().collect();
        let scroll = std::mem::take(&mut self.scroll_to_selected);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for c in &rows[range] {
                    let selected = self.selected.as_deref() == Some(c.guide_number.as_str());
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                    let visuals = ui.visuals();
                    if selected {
                        ui.painter()
                            .rect_filled(rect, 4.0, visuals.selection.bg_fill);
                    } else if resp.hovered() {
                        ui.painter()
                            .rect_filled(rect, 4.0, visuals.widgets.hovered.weak_bg_fill);
                    }
                    let drm = c.is_drm();
                    let text_color = if drm {
                        visuals.weak_text_color()
                    } else {
                        visuals.strong_text_color()
                    };
                    let mut row = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect.shrink2(vec2(6.0, 0.0)))
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    row.add_sized(
                        [52.0, row_h],
                        egui::Label::new(
                            RichText::new(&c.guide_number).monospace().color(text_color),
                        )
                        .selectable(false),
                    );
                    let title = self
                        .dvr
                        .on_now_title(&c.guide_number)
                        .map(|t| format!("{}  ·  {t}", c.guide_name))
                        .unwrap_or_else(|| c.guide_name.clone());
                    row.add(
                        egui::Label::new(RichText::new(title).color(text_color))
                            .selectable(false)
                            .truncate(),
                    );
                    row.with_layout(Layout::right_to_left(Align::Center), |row| {
                        let fav = c.is_favorite();
                        let star_text = RichText::new(if fav { "★" } else { "☆" }).color(if fav {
                            Color32::from_rgb(250, 200, 60)
                        } else {
                            row.visuals().weak_text_color()
                        });
                        if row
                            .add(egui::Button::new(star_text).frame(false))
                            .on_hover_text(if fav {
                                "Remove from favorites"
                            } else {
                                "Add to favorites"
                            })
                            .clicked()
                        {
                            star = Some(c.guide_number.clone());
                        }
                        for tag in tags(c) {
                            row.label(RichText::new(tag).small().weak());
                        }
                    });
                    if drm {
                        resp.clone()
                            .on_hover_text("Copy-protected: can't be played");
                    }
                    if resp.double_clicked() {
                        double = Some(c.guide_number.clone());
                    } else if resp.clicked() {
                        clicked = Some(c.guide_number.clone());
                    }
                    if selected && scroll {
                        resp.scroll_to_me(Some(Align::Center));
                    }
                }
            });
        if let Some(n) = star {
            self.toggle_favorite(&ctx, &n);
        } else if let Some(n) = double {
            self.play(&n);
        } else if let Some(n) = clicked {
            self.select(&n);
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
                .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -24.0))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(&t.text));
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

/// Small tags after a channel's name: HD and the video codec.
fn tags(c: &Channel) -> Vec<String> {
    let mut t = Vec::new();
    if let Some(v) = &c.video_codec {
        t.push(match v.as_str() {
            "MPEG2" => "MPEG-2".to_string(),
            "H264" => "H.264".to_string(),
            other => other.to_string(),
        });
    }
    if c.is_hd() {
        t.push("HD".into());
    }
    if c.is_drm() {
        t.push("DRM".into());
    }
    t
}

impl eframe::App for App {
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
        self.poll_jobs();
        if let Some(n) = self.autoplay.take_if(|_| self.list.len_all() > 0) {
            self.play(&n);
        }
        self.handle_keys(&ctx);
        let vol = if self.settings.muted {
            0.0
        } else {
            self.settings.volume
        };
        self.playback.audio.set_volume(vol);
        let now = Instant::now();
        self.playback.update(&ctx, now);
        if self.playback.take_lineup_reload() {
            self.reload_lineup(&ctx);
        }
        if !self.playback.has_pending() {
            self.stepping = false;
        }
        self.playback.set_audio_delay(self.settings.audio_delay_ms);
        for msg in self.tick_dvr(&ctx) {
            self.toast(msg);
        }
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
            if self.playback.is_active() {
                egui::Panel::bottom("controls").show(ui, |ui| {
                    ui.add_space(4.0);
                    self.controls(ui);
                    ui.add_space(4.0);
                });
            }
            egui::Panel::left("channels")
                .resizable(true)
                .default_size(300.0)
                .show(ui, |ui| self.sidebar(ui));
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
        self.guide_window(&ctx);
        let mut scan_actions = self.scan.update(&ctx, now);
        scan_actions.extend(self.scan.ui(&ctx, now));
        for a in scan_actions {
            match a {
                // The scan cuts every stream; stop ours cleanly first.
                scan::Action::StopPlayback => self.playback.stop(now),
                scan::Action::ReloadLineup => self.reload_lineup(&ctx),
            }
        }
        self.about(&ctx);
        self.draw_toast(&ctx);
        self.maybe_screenshot(&ctx);
    }

    fn on_exit(&mut self) {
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
    fn tags_show_codec_and_hd() {
        let c: Channel = serde_json::from_str(
            r#"{"GuideNumber":"2.1","GuideName":"X","VideoCodec":"MPEG2","HD":1,"DRM":1}"#,
        )
        .unwrap();
        assert_eq!(tags(&c), ["MPEG-2", "HD", "DRM"]);
    }
}
