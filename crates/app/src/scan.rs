//! The channel scan window: pick a source, confirm, watch progress, stop if needed, and
//! reload the lineup at the end.
//!
//! A scan **replaces the tuner's lineup** and stops every stream on the device (other
//! apps and TVs too), and takes about 10 minutes. So it starts only from the explicit
//! "Replace lineup and scan" button of the confirmation step; nothing starts one
//! automatically. A scan already running (started on the tuner's web page, or another
//! app) is shown with its progress and can be stopped.
//!
//! The decisions are in [`ScanFlow`] (pure, tested); [`ScanWindow`] draws it and runs
//! the requests on background threads.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

use device::{Device, LineupStatus, TunerStatus, truthy};

use crate::jobs::Job;

/// Progress is read this often while a scan runs (as the tuner's web page does).
const POLL: Duration = Duration::from_secs(1);
/// Right after a start, the tuner may still report "not scanning" for a moment; only
/// after seeing it scan, or this long, does "not scanning" mean finished.
const START_GRACE: Duration = Duration::from_secs(5);

/// Where the scan window is.
#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Closed,
    /// Reading `lineup_status.json` and `status.json`.
    Loading,
    /// Pick a source; `possible` false means the tuner says no scan can run now.
    Setup {
        sources: Vec<String>,
        source: String,
        possible: bool,
        /// What the tuners are showing right now ("tuner0: 7.1 KFAK").
        busy: Vec<String>,
    },
    /// "This replaces the lineup…": the only way to [`Stage::Starting`].
    Confirm {
        source: String,
        busy: Vec<String>,
    },
    /// The start request is on its way.
    Starting {
        source: String,
    },
    Running {
        progress: u32,
        found: u32,
        since: Instant,
        seen_running: bool,
    },
    /// "Stop the scan? The lineup may be incomplete."
    ConfirmAbort {
        progress: u32,
        found: u32,
    },
    Aborting,
    Done {
        found: Option<u32>,
        aborted: bool,
    },
    Failed(String),
}

/// What the app must do for the scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Stop our own playback before the scan cuts it.
    StopPlayback,
    /// The scan ended: load the new lineup.
    ReloadLineup,
}

/// The scan's state machine (no GUI, no threads).
#[derive(Debug, Clone)]
pub struct ScanFlow {
    pub stage: Stage,
    /// Found count of the last poll, kept for the summary after a stop.
    last_found: Option<u32>,
}

impl Default for ScanFlow {
    fn default() -> Self {
        Self {
            stage: Stage::Closed,
            last_found: None,
        }
    }
}

impl ScanFlow {
    pub fn open(&mut self) {
        if matches!(
            self.stage,
            Stage::Closed | Stage::Done { .. } | Stage::Failed(_)
        ) {
            self.stage = Stage::Loading;
        }
    }

    /// The window may close (not while a request is on its way or a scan runs: the
    /// window is how it's watched; closing then only hides it).
    pub fn close(&mut self) {
        if matches!(
            self.stage,
            Stage::Loading
                | Stage::Setup { .. }
                | Stage::Confirm { .. }
                | Stage::Done { .. }
                | Stage::Failed(_)
        ) {
            self.stage = Stage::Closed;
        }
    }

    /// The tuner's state arrived for the setup step (or a scan is already running).
    pub fn loaded(&mut self, ls: &LineupStatus, tuners: &[TunerStatus], now: Instant) {
        if ls.scanning() {
            self.stage = Stage::Running {
                progress: ls.progress.unwrap_or(0),
                found: ls.found.unwrap_or(0),
                since: now,
                seen_running: true,
            };
            return;
        }
        let sources = if ls.source_list.is_empty() {
            ls.source.iter().cloned().collect()
        } else {
            ls.source_list.clone()
        };
        let source = ls
            .source
            .clone()
            .filter(|s| sources.contains(s))
            .or_else(|| sources.first().cloned())
            .unwrap_or_default();
        self.stage = Stage::Setup {
            possible: truthy(&ls.scan_possible) && !sources.is_empty(),
            sources,
            source,
            busy: busy_list(tuners),
        };
    }

    pub fn failed(&mut self, msg: String) {
        self.stage = Stage::Failed(msg);
    }

    /// "Start scan…" in the setup step: ask first.
    pub fn ask(&mut self) {
        if let Stage::Setup {
            source,
            busy,
            possible: true,
            ..
        } = &self.stage
        {
            self.stage = Stage::Confirm {
                source: source.clone(),
                busy: busy.clone(),
            };
        }
    }

    pub fn set_source(&mut self, s: &str) {
        if let Stage::Setup {
            source, sources, ..
        } = &mut self.stage
            && sources.iter().any(|x| x == s)
        {
            *source = s.to_string();
        }
    }

    /// The user confirmed: stop our playback, then send the start. Returns the source to
    /// start on (None if not at the confirmation step).
    pub fn confirm(&mut self) -> Option<(String, Action)> {
        let Stage::Confirm { source, .. } = &self.stage else {
            return None;
        };
        let source = source.clone();
        self.stage = Stage::Starting {
            source: source.clone(),
        };
        self.last_found = None;
        Some((source, Action::StopPlayback))
    }

    /// The tuner answered the start request.
    pub fn started(&mut self, r: Result<(), String>, now: Instant) {
        if !matches!(self.stage, Stage::Starting { .. }) {
            return;
        }
        self.stage = match r {
            Ok(()) => Stage::Running {
                progress: 0,
                found: 0,
                since: now,
                seen_running: false,
            },
            Err(e) => Stage::Failed(format!(
                "The tuner didn't start the scan: {e}. If it's recording or in use by \
                 another app, try again when it's free."
            )),
        };
    }

    /// A progress poll. Returns `ReloadLineup` when the scan is over.
    pub fn polled(&mut self, ls: &LineupStatus, now: Instant) -> Option<Action> {
        match &mut self.stage {
            Stage::Running {
                progress,
                found,
                since,
                seen_running,
            } => {
                if ls.scanning() {
                    *seen_running = true;
                    *progress = ls.progress.unwrap_or(*progress).min(100);
                    *found = ls.found.unwrap_or(*found);
                    self.last_found = Some(*found);
                    None
                } else if *seen_running || now.saturating_duration_since(*since) >= START_GRACE {
                    self.stage = Stage::Done {
                        found: self.last_found,
                        aborted: false,
                    };
                    Some(Action::ReloadLineup)
                } else {
                    None
                }
            }
            Stage::ConfirmAbort { progress, found } => {
                if ls.scanning() {
                    *progress = ls.progress.unwrap_or(*progress).min(100);
                    *found = ls.found.unwrap_or(*found);
                    self.last_found = Some(*found);
                    None
                } else {
                    // Finished while the user was deciding.
                    self.stage = Stage::Done {
                        found: self.last_found,
                        aborted: false,
                    };
                    Some(Action::ReloadLineup)
                }
            }
            Stage::Aborting if !ls.scanning() => {
                self.stage = Stage::Done {
                    found: self.last_found,
                    aborted: true,
                };
                Some(Action::ReloadLineup)
            }
            _ => None,
        }
    }

    /// "Stop scan": ask first.
    pub fn ask_abort(&mut self) {
        if let Stage::Running {
            progress, found, ..
        } = self.stage
        {
            self.stage = Stage::ConfirmAbort { progress, found };
        }
    }

    /// Keep scanning after all.
    pub fn keep_scanning(&mut self, now: Instant) {
        if let Stage::ConfirmAbort { progress, found } = self.stage {
            self.stage = Stage::Running {
                progress,
                found,
                since: now,
                seen_running: true,
            };
        }
    }

    /// Stop confirmed: returns true when the abort request should be sent.
    pub fn abort(&mut self) -> bool {
        if matches!(self.stage, Stage::ConfirmAbort { .. }) {
            self.stage = Stage::Aborting;
            return true;
        }
        false
    }

    /// True while progress should be polled.
    pub fn polling(&self) -> bool {
        matches!(
            self.stage,
            Stage::Running { .. } | Stage::ConfirmAbort { .. } | Stage::Aborting
        )
    }

    /// Machine-readable stage (screenshot JSON).
    pub fn name(&self) -> &'static str {
        match self.stage {
            Stage::Closed => "closed",
            Stage::Loading => "loading",
            Stage::Setup { .. } => "setup",
            Stage::Confirm { .. } => "confirm",
            Stage::Starting { .. } => "starting",
            Stage::Running { .. } => "running",
            Stage::ConfirmAbort { .. } => "confirm_abort",
            Stage::Aborting => "aborting",
            Stage::Done { .. } => "done",
            Stage::Failed(_) => "failed",
        }
    }
}

fn busy_list(tuners: &[TunerStatus]) -> Vec<String> {
    tuners
        .iter()
        .filter_map(|t| t.what().map(|w| format!("{}: {w}", t.resource)))
        .collect()
}

type Loaded = Result<(LineupStatus, Vec<TunerStatus>), device::Error>;

/// The window, with its background requests.
#[derive(Default)]
pub struct ScanWindow {
    pub flow: ScanFlow,
    device: Option<Device>,
    load: Option<Job<Loaded>>,
    start: Option<Job<Result<(), device::Error>>>,
    abort: Option<Job<Result<(), device::Error>>>,
    poll: Option<Job<Result<LineupStatus, device::Error>>>,
    next_poll: Option<Instant>,
    poll_errors: u32,
    /// Hidden while a scan runs in the background (reopened from the top bar).
    visible: bool,
}

impl ScanWindow {
    pub fn set_device(&mut self, d: Option<Device>) {
        self.device = d;
        self.flow = ScanFlow::default();
        self.visible = false;
    }

    /// Open from the top bar's "Scan channels" button.
    pub fn open(&mut self, ctx: &egui::Context) {
        self.visible = true;
        if !self.flow.polling() {
            self.flow.open();
            self.fetch_state(ctx);
        }
    }

    /// At connect: if a scan is already running on the tuner, show it.
    pub fn check_running(&mut self, ctx: &egui::Context) {
        if let Some(d) = self.device.clone() {
            self.poll = Some(Job::spawn(ctx, move || d.lineup_status()));
        }
    }

    fn fetch_state(&mut self, ctx: &egui::Context) {
        if let Some(d) = self.device.clone() {
            self.load = Some(Job::spawn(ctx, move || {
                let ls = d.lineup_status()?;
                // Which tuners are busy, for the warning (best effort).
                let tuners = d.status().unwrap_or_default();
                Ok((ls, tuners))
            }));
        }
    }

    /// Poll the background work; returns actions for the app.
    pub fn update(&mut self, ctx: &egui::Context, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Some(j) = &self.load
            && let Some(r) = j.poll()
        {
            self.load = None;
            match r {
                Ok((ls, tuners)) => self.flow.loaded(&ls, &tuners, now),
                Err(e) => self.flow.failed(e.to_string()),
            }
        }
        if let Some(j) = &self.start
            && let Some(r) = j.poll()
        {
            self.start = None;
            self.flow.started(r.map_err(|e| e.to_string()), now);
            self.next_poll = Some(now + POLL);
        }
        if let Some(j) = &self.abort
            && let Some(r) = j.poll()
        {
            self.abort = None;
            if let Err(e) = r {
                self.flow
                    .failed(format!("The tuner didn't stop the scan: {e}"));
            }
            self.next_poll = Some(now);
        }
        if let Some(j) = &self.poll
            && let Some(r) = j.poll()
        {
            self.poll = None;
            match r {
                Ok(ls) => {
                    self.poll_errors = 0;
                    if matches!(self.flow.stage, Stage::Closed) {
                        // The connect-time check: a scan already running.
                        if ls.scanning() {
                            self.flow.loaded(&ls, &[], now);
                            self.visible = true;
                        }
                    } else if let Some(a) = self.flow.polled(&ls, now) {
                        actions.push(a);
                    }
                }
                Err(e) => {
                    self.poll_errors += 1;
                    if self.poll_errors == 3 {
                        log::warn!("scan progress unavailable: {e}");
                    }
                }
            }
            self.next_poll = Some(now + POLL);
        }
        if self.flow.polling() {
            if self.poll.is_none()
                && self.next_poll.is_none_or(|t| now >= t)
                && let Some(d) = self.device.clone()
            {
                self.poll = Some(Job::spawn(ctx, move || d.lineup_status()));
                self.next_poll = None;
            }
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        actions
    }

    fn send_start(&mut self, ctx: &egui::Context, source: String) {
        if let Some(d) = self.device.clone() {
            log::info!("scan confirmed by the user: starting on {source}");
            self.start = Some(Job::spawn(ctx, move || d.scan_start(&source)));
        }
    }

    fn send_abort(&mut self, ctx: &egui::Context) {
        if let Some(d) = self.device.clone() {
            log::info!("scan stop confirmed by the user");
            self.abort = Some(Job::spawn(ctx, move || d.scan_abort()));
        }
    }

    /// Draw the window; returns actions (stop playback before a start).
    pub fn ui(&mut self, ctx: &egui::Context, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        if !self.visible || self.flow.stage == Stage::Closed {
            return actions;
        }
        let mut open = true;
        let mut cmd = None;
        egui::Window::new("Channel scan")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                cmd = self.body(ui);
            });
        match cmd {
            Some(Cmd::Ask) => self.flow.ask(),
            Some(Cmd::Source(s)) => self.flow.set_source(&s),
            Some(Cmd::Back) => {
                self.flow.open();
                self.fetch_state(ctx);
            }
            Some(Cmd::Confirm) => {
                if let Some((source, a)) = self.flow.confirm() {
                    actions.push(a);
                    self.send_start(ctx, source);
                }
            }
            Some(Cmd::AskAbort) => self.flow.ask_abort(),
            Some(Cmd::KeepScanning) => self.flow.keep_scanning(now),
            Some(Cmd::Abort) => {
                if self.flow.abort() {
                    self.send_abort(ctx);
                }
            }
            Some(Cmd::Close) => {
                self.flow.close();
                self.visible = false;
            }
            None => {}
        }
        if !open {
            self.flow.close();
            self.visible = false;
        }
        actions
    }

    fn body(&self, ui: &mut egui::Ui) -> Option<Cmd> {
        let warn = Color32::from_rgb(250, 200, 60);
        let mut cmd = None;
        match &self.flow.stage {
            Stage::Closed => {}
            Stage::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Asking the tuner…");
                });
            }
            Stage::Setup {
                sources,
                source,
                possible,
                busy,
            } => {
                ui.label("Find the channels the tuner can receive now. Use it after moving the antenna, or when channels stop working.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("Signal source:");
                    egui::ComboBox::from_id_salt("scan-source")
                        .selected_text(source.as_str())
                        .show_ui(ui, |ui| {
                            for s in sources {
                                if ui.selectable_label(s == source, s).clicked() {
                                    cmd = Some(Cmd::Source(s.clone()));
                                }
                            }
                        });
                });
                if !busy.is_empty() {
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("In use now: {}", busy.join(", "))).color(warn));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let start = ui.add_enabled(*possible, egui::Button::new("Start scan…"));
                    let start = if *possible {
                        start
                    } else {
                        start.on_disabled_hover_text(
                            "The tuner says a scan can't run now (a scan or recording may be in progress).",
                        )
                    };
                    if start.clicked() {
                        cmd = Some(Cmd::Ask);
                    }
                    if ui.button("Cancel").clicked() {
                        cmd = Some(Cmd::Close);
                    }
                });
                if !possible {
                    ui.label(
                        RichText::new("The tuner says a scan can't run right now.").color(warn),
                    );
                }
            }
            Stage::Confirm { source, busy } => {
                ui.label(RichText::new("Replace the channel lineup?").strong());
                ui.add_space(4.0);
                ui.label(format!(
                    "Scanning ({source}) replaces the tuner's channel lineup with what it finds now. \
                     It stops anything playing on this tuner, including other apps and TVs, and \
                     takes about 10 minutes. Favorites on channels that aren't found again are lost."
                ));
                if !busy.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("These will stop: {}", busy.join(", "))).color(warn),
                    );
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Replace lineup and scan").color(warn))
                        .clicked()
                    {
                        cmd = Some(Cmd::Confirm);
                    }
                    if ui.button("Cancel").clicked() {
                        cmd = Some(Cmd::Back);
                    }
                });
            }
            Stage::Starting { source } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Starting the scan ({source})…"));
                });
            }
            Stage::Running {
                progress, found, ..
            } => {
                ui.label(format!("Scanning… {found} channels found"));
                ui.add(egui::ProgressBar::new(*progress as f32 / 100.0).show_percentage());
                ui.label(
                    RichText::new("You can close this window; the scan continues on the tuner.")
                        .small()
                        .weak(),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Stop scan…").clicked() {
                        cmd = Some(Cmd::AskAbort);
                    }
                    if ui.button("Hide").clicked() {
                        cmd = Some(Cmd::Close);
                    }
                });
            }
            Stage::ConfirmAbort { progress, found } => {
                ui.label(RichText::new("Stop the scan?").strong());
                ui.label(format!(
                    "{progress} % done, {found} channels found. If you stop now, the lineup \
                     may be incomplete; run a full scan later."
                ));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Stop scan").color(warn)).clicked() {
                        cmd = Some(Cmd::Abort);
                    }
                    if ui.button("Keep scanning").clicked() {
                        cmd = Some(Cmd::KeepScanning);
                    }
                });
            }
            Stage::Aborting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Stopping the scan…");
                });
            }
            Stage::Done { found, aborted } => {
                let text = match (aborted, found) {
                    (true, _) => "Scan stopped. The lineup may be incomplete; run a full scan when you can.".to_string(),
                    (false, Some(0)) => "Scan finished, but no channels were found. Check the antenna (or cable) connection and the source, then scan again.".to_string(),
                    (false, Some(n)) => format!("Scan finished: {n} channels found. The channel list is updated."),
                    (false, None) => "Scan finished. The channel list is updated.".to_string(),
                };
                ui.label(text);
                ui.add_space(6.0);
                if ui.button("Close").clicked() {
                    cmd = Some(Cmd::Close);
                }
            }
            Stage::Failed(e) => {
                ui.label(RichText::new(e).color(Color32::from_rgb(235, 110, 100)));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Try again").clicked() {
                        cmd = Some(Cmd::Back);
                    }
                    if ui.button("Close").clicked() {
                        cmd = Some(Cmd::Close);
                    }
                });
            }
        }
        cmd
    }

    /// Fields for the screenshot JSON.
    pub fn shot_fields(&self) -> serde_json::Value {
        let (progress, found) = match &self.flow.stage {
            Stage::Running {
                progress, found, ..
            }
            | Stage::ConfirmAbort { progress, found } => (Some(*progress), Some(*found)),
            Stage::Done { found, .. } => (None, *found),
            _ => (None, None),
        };
        serde_json::json!({
            "scan": self.flow.name(),
            "scan_progress": progress,
            "scan_found": found,
        })
    }
}

enum Cmd {
    Ask,
    Source(String),
    Back,
    Confirm,
    AskAbort,
    KeepScanning,
    Abort,
    Close,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle(sources: &[&str], source: &str, possible: u8) -> LineupStatus {
        serde_json::from_value(serde_json::json!({
            "ScanInProgress": 0, "ScanPossible": possible,
            "Source": source, "SourceList": sources,
        }))
        .unwrap()
    }

    fn scanning(progress: u32, found: u32) -> LineupStatus {
        serde_json::from_value(serde_json::json!({
            "ScanInProgress": 1, "Progress": progress, "Found": found,
        }))
        .unwrap()
    }

    fn busy_tuner() -> TunerStatus {
        serde_json::from_value(serde_json::json!({
            "Resource": "tuner1", "VctNumber": "7.1", "VctName": "KFAK", "Frequency": 177000000,
        }))
        .unwrap()
    }

    #[test]
    fn nothing_starts_without_the_confirmation() {
        let t = Instant::now();
        let mut f = ScanFlow::default();
        // Confirming from anywhere but the confirmation step does nothing.
        assert!(f.confirm().is_none());
        f.open();
        f.loaded(
            &idle(&["Antenna", "Cable"], "Antenna", 1),
            &[busy_tuner()],
            t,
        );
        assert!(f.confirm().is_none());
        assert_eq!(f.name(), "setup");
        f.set_source("Cable");
        f.set_source("Satellite"); // not offered: ignored
        f.ask();
        let Stage::Confirm { source, busy } = &f.stage else {
            panic!("{:?}", f.stage)
        };
        assert_eq!(source, "Cable");
        assert_eq!(busy, &["tuner1: 7.1 KFAK"]);
        assert_eq!(
            f.confirm(),
            Some(("Cable".to_string(), Action::StopPlayback))
        );
        assert_eq!(f.name(), "starting");
        // A second confirm can't send a second start.
        assert!(f.confirm().is_none());
    }

    #[test]
    fn scan_not_possible_keeps_the_start_closed() {
        let t = Instant::now();
        let mut f = ScanFlow::default();
        f.open();
        f.loaded(&idle(&["Antenna"], "Antenna", 0), &[], t);
        assert!(matches!(
            f.stage,
            Stage::Setup {
                possible: false,
                ..
            }
        ));
        f.ask();
        assert_eq!(f.name(), "setup");
    }

    #[test]
    fn progress_then_done_then_reload() {
        let t = Instant::now();
        let mut f = ScanFlow::default();
        f.open();
        f.loaded(&idle(&["Antenna"], "Antenna", 1), &[], t);
        f.ask();
        f.confirm();
        f.started(Ok(()), t);
        // The tuner hasn't flipped to "scanning" yet: not finished.
        assert_eq!(
            f.polled(
                &idle(&["Antenna"], "Antenna", 1),
                t + Duration::from_secs(1)
            ),
            None
        );
        assert_eq!(
            f.polled(&scanning(40, 12), t + Duration::from_secs(2)),
            None
        );
        assert!(matches!(
            f.stage,
            Stage::Running {
                progress: 40,
                found: 12,
                ..
            }
        ));
        assert_eq!(
            f.polled(
                &idle(&["Antenna"], "Antenna", 1),
                t + Duration::from_secs(3)
            ),
            Some(Action::ReloadLineup)
        );
        assert_eq!(
            f.stage,
            Stage::Done {
                found: Some(12),
                aborted: false
            }
        );
    }

    #[test]
    fn a_start_the_tuner_never_acts_on_ends_after_the_grace() {
        let t = Instant::now();
        let mut f = ScanFlow::default();
        f.open();
        f.loaded(&idle(&["Antenna"], "Antenna", 1), &[], t);
        f.ask();
        f.confirm();
        f.started(Ok(()), t);
        let idle = idle(&["Antenna"], "Antenna", 1);
        assert_eq!(f.polled(&idle, t + START_GRACE), Some(Action::ReloadLineup));
        assert_eq!(
            f.stage,
            Stage::Done {
                found: None,
                aborted: false
            }
        );
    }

    #[test]
    fn refused_start_and_abort() {
        let t = Instant::now();
        let mut f = ScanFlow::default();
        f.open();
        f.loaded(&idle(&["Antenna"], "Antenna", 1), &[], t);
        f.ask();
        f.confirm();
        f.started(Err("The tuner answered 503 to the scan request".into()), t);
        let Stage::Failed(m) = &f.stage else { panic!() };
        assert!(m.contains("503") && m.contains("try again"));

        // A scan already running (started elsewhere): shown, and can be stopped.
        let mut g = ScanFlow::default();
        g.loaded(&scanning(70, 30), &[], t);
        assert_eq!(g.name(), "running");
        assert!(!g.abort()); // not without asking
        g.ask_abort();
        g.keep_scanning(t);
        assert_eq!(g.name(), "running");
        g.ask_abort();
        assert!(g.abort());
        assert_eq!(g.name(), "aborting");
        assert_eq!(g.polled(&scanning(71, 30), t), None);
        assert_eq!(
            g.polled(&idle(&["Antenna"], "Antenna", 1), t),
            Some(Action::ReloadLineup)
        );
        assert!(matches!(g.stage, Stage::Done { aborted: true, .. }));
    }

    /// The whole button path against the fake tuner: confirm → start → progress →
    /// finished → the lineup changed. (Never against a real tuner.)
    #[test]
    fn the_window_scans_the_fake_tuner() {
        let h = fake_tuner::FakeTuner::builder()
            .scan_duration(Duration::from_millis(1500))
            .start()
            .unwrap();
        let dev = Device::new(device::Host::parse(&h.api_host()).unwrap());
        let ctx = egui::Context::default();
        let mut w = ScanWindow::default();
        w.set_device(Some(dev.clone()));
        w.open(&ctx);
        let run = |w: &mut ScanWindow, until: &dyn Fn(&ScanWindow) -> bool| {
            let end = Instant::now() + Duration::from_secs(10);
            let mut acts = Vec::new();
            while !until(w) && Instant::now() < end {
                acts.extend(w.update(&ctx, Instant::now()));
                std::thread::sleep(Duration::from_millis(20));
            }
            acts
        };
        run(&mut w, &|w| w.flow.name() == "setup");
        w.flow.ask();
        let (source, a) = w.flow.confirm().unwrap();
        assert_eq!(a, Action::StopPlayback);
        w.send_start(&ctx, source);
        let mut seen_progress = false;
        let acts = run(&mut w, &|w| w.flow.name() == "done");
        if let Stage::Done { found, .. } = &w.flow.stage {
            seen_progress = found.is_some();
        }
        assert_eq!(acts, [Action::ReloadLineup]);
        assert!(seen_progress, "progress was polled while scanning");
        let lineup = dev.lineup().unwrap();
        assert!(lineup.iter().any(|c| c.guide_number == "11.1"));
    }
}
