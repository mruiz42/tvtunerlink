//! Scheduled recordings and the cached program guide.
//!
//! Recordings run only while the app is open. A slot whose window passes while the
//! process is gone is marked missed on the next launch. The same channel the user is
//! watching shares that capture; a second channel needs a free tuner and never takes
//! the one they just started.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;

use device::{
    CancelToken, Device, FileIndex, Guide, Program, RecState, Recording, StreamOpts, TunerStream,
    cache_is_stale, can_start, due, fetch_xmltv, mark_missed, next_week, overlaps, pad_window,
    parse_xmltv, store_cache, with_duration,
};

use crate::ingest::{TeeFile, unix_now};
use crate::jobs::Job;

/// What the viewer is doing, for the "don't steal their tuner" check.
pub struct Live {
    pub guide_number: String,
    /// The rewind ring is up, so a recording of this channel can share the socket.
    pub sharing: bool,
    /// Recordings that kept a tuner after the viewer left that channel.
    pub adopted: u32,
}

/// A lineup entry the scheduler can tune.
pub struct Chan {
    pub url: String,
    pub drm: bool,
    pub name: String,
}

struct RecJob {
    id: u64,
    token: CancelToken,
    done: Receiver<std::result::Result<(), String>>,
}

/// A finished recording being indexed (or its cached index being read).
struct IndexJob {
    id: u64,
    done: Receiver<Option<Arc<FileIndex>>>,
}

/// Recordings on disk, for the Recordings header.
pub struct Storage {
    pub count: usize,
    pub bytes: u64,
    pub free: Option<u64>,
}

struct TeeLink {
    id: u64,
    tee: Arc<Mutex<Option<TeeFile>>>,
}

pub struct Dvr {
    dir: PathBuf,
    slots: Vec<Recording>,
    jobs: Vec<RecJob>,
    tees: Vec<TeeLink>,
    guide: Guide,
    guide_error: Option<String>,
    guide_job: Option<Job<Result<Guide, String>>>,
    guide_started: bool,
    next_id: u64,
    /// Slots we already told the user we can't start (tuner busy).
    warned: Vec<u64>,
    dirty: bool,
    index_jobs: Vec<IndexJob>,
    /// Indexes of finished recordings, kept for playback once read.
    indexes: Vec<(u64, Arc<FileIndex>)>,
    /// Recordings already indexed or tried this launch.
    index_tried: HashSet<u64>,
}

/// What the scheduler needs for one pass, besides the lineup lookup.
pub struct Drive<'a> {
    pub device: Option<&'a Device>,
    pub tuner_count: u32,
    pub live: Option<&'a Live>,
    pub share_tee: Option<Arc<Mutex<Option<TeeFile>>>>,
    pub lineup_ready: bool,
}

impl Dvr {
    pub fn open(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(dir.join("recordings"));
        let mut slots: Vec<Recording> = fs::read_to_string(dir.join("schedule.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        mark_missed(&mut slots, unix_now());
        let next_id = slots.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        let mut dvr = Self {
            dir,
            slots,
            jobs: Vec::new(),
            tees: Vec::new(),
            guide: Guide::default(),
            guide_error: None,
            guide_job: None,
            guide_started: false,
            next_id,
            warned: Vec::new(),
            dirty: true,
            index_jobs: Vec::new(),
            indexes: Vec::new(),
            index_tried: HashSet::new(),
        };
        dvr.save();
        dvr
    }

    pub fn slots(&self) -> &[Recording] {
        &self.slots
    }

    pub fn guide_error(&self) -> Option<&str> {
        self.guide_error.as_deref()
    }

    pub fn on_now_title(&self, guide_number: &str) -> Option<&str> {
        self.on_air(guide_number).map(|p| p.title.as_str())
    }

    /// The programme on now for one channel.
    pub fn on_air<'a>(&'a self, guide_number: &str) -> Option<&'a Program> {
        self.guide.on_now(guide_number, unix_now())
    }

    /// The programme that follows the one on now.
    pub fn up_next<'a>(&'a self, guide_number: &str) -> Option<&'a Program> {
        self.guide
            .upcoming(guide_number, unix_now(), 2)
            .into_iter()
            .nth(1)
    }

    /// Programmes overlapping `[start, end)` for one channel.
    pub fn programs_between<'a>(
        &'a self,
        guide_number: &str,
        start: i64,
        end: i64,
    ) -> Vec<&'a Program> {
        self.guide.covering(guide_number, start, end)
    }

    /// A slot for this guide number is capturing right now.
    pub fn is_recording(&self, guide_number: &str) -> bool {
        self.slots
            .iter()
            .any(|s| s.state == RecState::Recording && s.guide_number == guide_number)
    }

    /// (guide number, title) for every slot that is capturing.
    pub fn recording_titles(&self) -> Vec<(String, String)> {
        self.slots
            .iter()
            .filter(|s| s.state == RecState::Recording)
            .map(|s| (s.guide_number.clone(), s.title.clone()))
            .collect()
    }

    /// Stop every capture, sync the partial file, and mark the slot done.
    ///
    /// A slot that has not started stays scheduled. Dedicated recorders get a short
    /// wait so `sync_all` can finish before the process exits.
    pub fn stop_in_progress(&mut self) {
        let ids: Vec<u64> = self
            .slots
            .iter()
            .filter(|s| s.state == RecState::Recording)
            .map(|s| s.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        for id in ids {
            self.finish(id);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        let jobs = std::mem::take(&mut self.jobs);
        for j in &jobs {
            let left = deadline.saturating_duration_since(Instant::now());
            let _ = j.done.recv_timeout(left);
        }
        self.save();
    }

    /// The capture running on a channel, if any.
    pub fn recording_on(&self, guide_number: &str) -> Option<u64> {
        self.slots
            .iter()
            .find(|s| s.state == RecState::Recording && s.guide_number == guide_number)
            .map(|s| s.id)
    }

    /// Stop a capture now. The file saved so far is kept, as if it had reached its
    /// end, and a weekly recording still comes back next week. Returns its title.
    pub fn stop(&mut self, id: u64) -> Option<String> {
        let title = self
            .slots
            .iter()
            .find(|s| s.id == id && s.state == RecState::Recording)?
            .title
            .clone();
        self.finish(id);
        self.save();
        Some(title)
    }

    /// Remove a recording that hasn't started. A weekly one stops repeating.
    /// Returns its title.
    pub fn cancel(&mut self, id: u64) -> Option<String> {
        let i = self
            .slots
            .iter()
            .position(|s| s.id == id && s.state == RecState::Scheduled)?;
        let slot = self.slots.remove(i);
        self.warned.retain(|w| *w != id);
        self.save();
        Some(slot.title)
    }

    /// Fetch the guide once per launch, and only hit the network when the cache is old.
    pub fn ensure_guide(&mut self, ctx: &egui::Context, device_auth: Option<&str>) {
        if self.guide_started {
            return;
        }
        self.guide_started = true;
        let cache = self.dir.join("guide.xml");
        let auth = device_auth.filter(|s| !s.is_empty()).map(|s| s.to_string());
        self.guide_job = Some(Job::spawn(ctx, move || load_guide(&cache, auth)));
    }

    pub fn schedule(
        &mut self,
        guide_number: &str,
        channel_name: &str,
        title: &str,
        start: i64,
        end: i64,
        weekly: bool,
    ) -> Result<(), String> {
        let now = unix_now();
        let (start, end) = pad_window(start, end, now);
        if overlaps(&self.slots, guide_number, start, end) {
            return Err(format!(
                "{title} overlaps a recording already set on {guide_number}"
            ));
        }
        let id = self.alloc();
        self.slots.push(Recording {
            id,
            guide_number: guide_number.to_string(),
            title: title.to_string(),
            start,
            end,
            weekly,
            state: RecState::Scheduled,
            channel_name: channel_name.to_string(),
            ..Recording::default()
        });
        self.dirty = true;
        self.save();
        Ok(())
    }

    /// From now, for `seconds` (padding is added on top).
    pub fn record_for(
        &mut self,
        guide_number: &str,
        channel_name: &str,
        title: &str,
        seconds: i64,
        weekly: bool,
    ) -> Result<(), String> {
        let now = unix_now();
        self.schedule(
            guide_number,
            channel_name,
            title,
            now,
            now + seconds.max(60),
            weekly,
        )
    }

    /// Record the program on now, from now until it ends, under its own title.
    /// Without a guide listing it's an hour, named after the channel. Returns the
    /// title and the listed end, for the message.
    pub fn record_show(
        &mut self,
        guide_number: &str,
        channel_name: &str,
    ) -> Result<(String, Option<i64>), String> {
        let now = unix_now();
        match self.on_air(guide_number).map(|p| (p.title.clone(), p.stop)) {
            Some((title, stop)) if stop > now + 60 => {
                self.schedule(guide_number, channel_name, &title, now, stop, false)?;
                Ok((title, Some(stop)))
            }
            _ => {
                self.record_for(guide_number, channel_name, channel_name, 3600, false)?;
                Ok((channel_name.to_string(), None))
            }
        }
    }

    /// Where a recording stopped playing, and whether it was watched to the end.
    /// Saved at once: the caller calls this on stop and every few seconds.
    pub fn set_progress(&mut self, id: u64, at: Duration, watched: bool) {
        let Some(s) = self.slots.iter_mut().find(|s| s.id == id) else {
            return;
        };
        let secs = if watched { 0 } else { at.as_secs() };
        let seen = s.watched || watched;
        if s.resume_secs == secs && s.watched == seen {
            return;
        }
        s.resume_secs = secs;
        s.watched = seen;
        self.save();
    }

    /// Remove a finished, missed or failed recording: its file, sidecar, index, and
    /// row. Returns its title.
    pub fn delete(&mut self, id: u64) -> Result<String, String> {
        let i = self
            .slots
            .iter()
            .position(|s| s.id == id && !s.is_open())
            .ok_or("Only a finished recording can be deleted")?;
        if let Some(path) = self.slots[i].path.clone() {
            let ts = PathBuf::from(&path);
            match fs::remove_file(&ts) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Couldn't delete {path}: {e}")),
            }
            let _ = fs::remove_file(ts.with_extension("idx"));
            let _ = fs::remove_file(ts.with_extension("json"));
        }
        let slot = self.slots.remove(i);
        self.indexes.retain(|(k, _)| *k != id);
        self.index_jobs.retain(|j| j.id != id);
        self.save();
        Ok(slot.title)
    }

    /// The keyframe index of a finished recording, once it's built or read.
    pub fn index(&self, id: u64) -> Option<Arc<FileIndex>> {
        self.indexes
            .iter()
            .find(|(k, _)| *k == id)
            .map(|(_, ix)| Arc::clone(ix))
    }

    /// Finished recordings: how many, their size, and the disk's free space.
    pub fn storage(&self) -> Storage {
        let done: Vec<&Recording> = self
            .slots
            .iter()
            .filter(|s| s.path.is_some() && !s.is_open())
            .collect();
        Storage {
            count: done.len(),
            bytes: done.iter().filter_map(|s| s.size_bytes).sum(),
            free: device::ring::disk_free(&self.dir),
        }
    }

    /// Index finished recordings that have no length yet (or whose index isn't
    /// loaded), one thread each, so the list shows durations and playback can seek.
    fn index_finished(&mut self) {
        let todo: Vec<(u64, PathBuf)> = self
            .slots
            .iter()
            .filter(|s| matches!(s.state, RecState::Done | RecState::Missed))
            .filter(|s| !self.index_tried.contains(&s.id))
            .filter(|s| !self.jobs.iter().any(|j| j.id == s.id))
            .filter_map(|s| s.path.as_ref().map(|p| (s.id, PathBuf::from(p))))
            .collect();
        for (id, ts) in todo {
            self.index_tried.insert(id);
            let (tx, rx) = channel();
            let _ = std::thread::Builder::new()
                .name("rec-index".into())
                .spawn(move || {
                    let _ = tx.send(load_or_build_index(&ts));
                });
            self.index_jobs.push(IndexJob { id, done: rx });
        }
        let mut finished = Vec::new();
        for j in &self.index_jobs {
            if let Ok(r) = j.done.try_recv() {
                finished.push((j.id, r));
            }
        }
        for (id, ix) in finished {
            self.index_jobs.retain(|j| j.id != id);
            let Some(ix) = ix else { continue };
            if let Some(s) = self.slots.iter_mut().find(|s| s.id == id) {
                let secs = ix.duration().as_secs();
                let size = ix.file_len();
                if s.duration_secs != Some(secs) || s.size_bytes != Some(size) {
                    s.duration_secs = Some(secs);
                    s.size_bytes = Some(size);
                    self.dirty = true;
                }
            }
            self.indexes.retain(|(k, _)| *k != id);
            self.indexes.push((id, ix));
        }
    }

    /// Drive the schedule. `channel` looks up a lineup entry. Messages are for toasts.
    pub fn tick(
        &mut self,
        drive: &Drive<'_>,
        channel: impl Fn(&str) -> Option<Chan>,
    ) -> Vec<String> {
        let mut notes = Vec::new();
        if let Some(job) = self.guide_job.as_ref().and_then(|j| j.poll()) {
            self.guide_job = None;
            match job {
                Ok(g) => {
                    self.guide = g;
                    self.guide_error = None;
                }
                Err(e) => self.guide_error = Some(e),
            }
        }
        let now = unix_now();
        let before = self.slots.clone();
        // Finish what we were writing, then mark anything we never started.
        let ending: Vec<u64> = self
            .slots
            .iter()
            .filter(|s| s.state == RecState::Recording && now >= s.end)
            .map(|s| s.id)
            .collect();
        for id in ending {
            self.finish(id);
        }
        mark_missed(&mut self.slots, now);
        for s in &mut self.slots {
            if s.state == RecState::Missed && self.warned.contains(&s.id) {
                s.error = Some("No tuner was free before this recording ended.".into());
            }
        }
        self.poll_jobs();
        self.index_finished();
        let due_ids: Vec<u64> = due(&self.slots, now).iter().map(|s| s.id).collect();
        for id in due_ids {
            if let Some(msg) = self.try_start(id, drive, &channel) {
                notes.push(msg);
            }
        }
        if self.slots != before || self.dirty {
            self.dirty = false;
            self.save();
        }
        notes
    }

    fn try_start(
        &mut self,
        id: u64,
        drive: &Drive<'_>,
        channel: &impl Fn(&str) -> Option<Chan>,
    ) -> Option<String> {
        let rec = self.slots.iter().find(|s| s.id == id)?.clone();
        if rec.state != RecState::Scheduled {
            return None;
        }
        let live = drive.live;
        let share_tee = drive.share_tee.clone();
        let tuner_count = drive.tuner_count;
        let lineup_ready = drive.lineup_ready;
        let Some(ch) = channel(&rec.guide_number) else {
            if !lineup_ready {
                return None;
            }
            self.fail(id, "That channel isn't in the lineup.");
            return Some(format!("Can't record {}: channel is gone", rec.title));
        };
        if ch.drm {
            self.fail(id, "Copy-protected channels can't be recorded.");
            return Some(format!("Can't record {}: copy-protected", rec.title));
        }
        let watching = live.is_some();
        let same = live.is_some_and(|l| l.guide_number == rec.guide_number);
        let share = same && live.is_some_and(|l| l.sharing) && share_tee.is_some();
        let adopted = live.map(|l| l.adopted).unwrap_or(0);
        let dedicated = self.jobs.len() as u32 + adopted;
        if !can_start(tuner_count, watching, share, dedicated) {
            if !self.warned.contains(&id) {
                self.warned.push(id);
                return Some(format!(
                    "Can't record {} yet — the tuner is in use. It will start if one frees up.",
                    rec.title
                ));
            }
            return None;
        }
        let path = self.dir.join("recordings").join(format!("{id}.ts"));
        let path_s = path.display().to_string();
        if share {
            let tee = share_tee.expect("checked");
            let file = match File::create(&path) {
                Ok(f) => f,
                Err(e) => {
                    self.fail(id, &e.to_string());
                    return Some(format!("Can't record {}: {e}", rec.title));
                }
            };
            *tee.lock().unwrap_or_else(|e| e.into_inner()) = Some(TeeFile {
                until: rec.end,
                file,
            });
            self.tees.push(TeeLink { id, tee });
            self.mark_recording(id, &path_s);
            return Some(format!("Recording {}", rec.title));
        }
        // A second channel (or this one, when we aren't already watching it).
        drive.device?;
        let seconds = (rec.end - unix_now()).max(1) as u64;
        let url = with_duration(&ch.url, seconds);
        let token = CancelToken::new();
        let done = record_stream(url, token.clone(), path);
        self.jobs.push(RecJob { id, token, done });
        self.mark_recording(id, &path_s);
        Some(format!("Recording {}", rec.title))
    }

    fn mark_recording(&mut self, id: u64, path: &str) {
        if let Some(s) = self.slots.iter_mut().find(|s| s.id == id) {
            s.state = RecState::Recording;
            s.path = Some(path.to_string());
            s.error = None;
            self.dirty = true;
        }
        self.warned.retain(|w| *w != id);
        self.write_sidecar(id);
    }

    fn fail(&mut self, id: u64, error: &str) {
        if let Some(s) = self.slots.iter_mut().find(|s| s.id == id) {
            s.state = RecState::Failed;
            s.error = Some(error.to_string());
            self.dirty = true;
        }
    }

    fn finish(&mut self, id: u64) {
        if let Some(i) = self.tees.iter().position(|t| t.id == id) {
            let link = self.tees.remove(i);
            if let Some(t) = link.tee.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = t.file.sync_all();
            }
        }
        if let Some(j) = self.jobs.iter().find(|j| j.id == id) {
            j.token.cancel();
        }
        let weekly = if let Some(s) = self.slots.iter_mut().find(|s| s.id == id) {
            if s.state != RecState::Recording {
                return;
            }
            s.state = RecState::Done;
            s.error = None;
            self.dirty = true;
            s.weekly
        } else {
            return;
        };
        self.write_sidecar(id);
        if weekly && let Some(done) = self.slots.iter().find(|s| s.id == id).cloned() {
            let new_id = self.alloc();
            if let Some(next) = next_week(&done, new_id) {
                self.slots.push(next);
            }
        }
    }

    fn poll_jobs(&mut self) {
        let mut done = Vec::new();
        for j in &self.jobs {
            if let Ok(r) = j.done.try_recv() {
                done.push((j.id, r));
            }
        }
        for (id, result) in done {
            self.jobs.retain(|j| j.id != id);
            let mut roll = false;
            if let Some(s) = self.slots.iter_mut().find(|s| s.id == id)
                && s.state == RecState::Recording
            {
                match result {
                    Ok(()) => {
                        s.state = RecState::Done;
                        roll = s.weekly;
                    }
                    Err(e) => {
                        s.state = RecState::Failed;
                        s.error = Some(e);
                    }
                }
                self.dirty = true;
            }
            self.write_sidecar(id);
            if roll && let Some(done_rec) = self.slots.iter().find(|s| s.id == id).cloned() {
                let new_id = self.alloc();
                if let Some(next) = next_week(&done_rec, new_id) {
                    self.slots.push(next);
                }
            }
        }
    }

    fn alloc(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn save(&mut self) {
        let Ok(text) = serde_json::to_string_pretty(&self.slots) else {
            return;
        };
        let tmp = self.dir.join("schedule.json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, self.dir.join("schedule.json"));
        }
        self.dirty = false;
    }

    fn write_sidecar(&self, id: u64) {
        let Some(s) = self.slots.iter().find(|s| s.id == id) else {
            return;
        };
        let path = self.dir.join("recordings").join(format!("{id}.json"));
        if let Ok(text) = serde_json::to_string_pretty(s) {
            let _ = fs::write(path, text);
        }
    }
}

/// The cached `.idx` beside a recording when it matches the file, else a fresh one
/// (saved for next time). `None` when the file can't be read.
fn load_or_build_index(ts: &Path) -> Option<Arc<FileIndex>> {
    let len = fs::metadata(ts).ok()?.len();
    let cache = ts.with_extension("idx");
    if let Some(ix) = FileIndex::load(&cache, len) {
        return Some(Arc::new(ix));
    }
    let ix = FileIndex::build(ts, &AtomicBool::new(false))
        .map_err(|e| log::warn!("couldn't index {}: {e}", ts.display()))
        .ok()?;
    if let Err(e) = ix.save(&cache) {
        log::warn!("couldn't save {}: {e}", cache.display());
    }
    Some(Arc::new(ix))
}

fn load_guide(cache: &Path, auth: Option<String>) -> Result<Guide, String> {
    let modified = fs::metadata(cache).and_then(|m| m.modified()).ok();
    if !cache_is_stale(modified, SystemTime::now())
        && let Ok(xml) = fs::read_to_string(cache)
    {
        return Ok(parse_xmltv(&xml));
    }
    let Some(auth) = auth else {
        if let Ok(xml) = fs::read_to_string(cache) {
            return Ok(parse_xmltv(&xml));
        }
        return Err("This tuner didn't include a guide token.".into());
    };
    match fetch_xmltv(&auth) {
        Ok(xml) => {
            let _ = store_cache(cache, &xml);
            Ok(parse_xmltv(&xml))
        }
        Err(e) => {
            if let Ok(xml) = fs::read_to_string(cache) {
                return Ok(parse_xmltv(&xml));
            }
            Err(e.to_string())
        }
    }
}

/// Record `url` until the tuner closes it (`duration`) or `token` is cancelled.
pub fn record_stream(
    url: String,
    token: CancelToken,
    path: PathBuf,
) -> Receiver<Result<(), String>> {
    let (tx, rx) = channel();
    let _ = std::thread::Builder::new()
        .name("tv-record".into())
        .spawn(move || {
            let result = (|| -> Result<(), String> {
                let mut stream = TunerStream::open(&url, &StreamOpts::default(), &token)
                    .map_err(|e| e.to_string())?;
                let mut f = File::create(&path).map_err(|e| e.to_string())?;
                let mut buf = [0u8; 65_536];
                loop {
                    if token.is_cancelled() {
                        break;
                    }
                    match stream.read(&mut buf).map_err(|e| e.to_string())? {
                        0 => break,
                        n => f.write_all(&buf[..n]).map_err(|e| e.to_string())?,
                    }
                }
                f.sync_all().map_err(|e| e.to_string())?;
                Ok(())
            })();
            let _ = tx.send(result);
        });
    rx
}

/// How far `now` is through a programme, 0–1. A zero-length slot stays at 0.
#[cfg_attr(not(test), allow(dead_code))]
pub fn program_progress(start: i64, stop: i64, now: i64) -> f32 {
    let span = (stop - start).max(1) as f32;
    ((now - start) as f32 / span).clamp(0.0, 1.0)
}

/// Clock only (`8:15 PM`), for the now-playing strip and the guide header.
pub fn format_clock(unix: i64) -> String {
    match local_tm(unix) {
        Some(tm) => {
            let h = tm.tm_hour;
            let (h12, am) = match h {
                0 => (12, "AM"),
                1..=11 => (h, "AM"),
                12 => (12, "PM"),
                _ => (h - 12, "PM"),
            };
            format!("{}:{:02} {}", h12, tm.tm_min, am)
        }
        None => unix.to_string(),
    }
}

/// Minutes and seconds, `1:05`.
/// A length or a position in a recording: `4:05`, or `1:02:03` past an hour.
pub fn format_length(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Bytes for people: `850 MB`, `2.1 GB`.
pub fn format_size(bytes: u64) -> String {
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    let b = bytes as f64;
    if b >= 100.0 * GB {
        format!("{:.0} GB", b / GB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else {
        format!("{:.0} MB", (b / MB).max(1.0))
    }
}

pub fn format_behind(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// Local wall time for the guide list. Falls back to the unix second.
pub fn format_when(unix: i64) -> String {
    match local_tm(unix) {
        Some(tm) => format_tm(&tm),
        None => unix.to_string(),
    }
}

fn local_tm(unix: i64) -> Option<libc::tm> {
    let t = unix as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    #[cfg(unix)]
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    #[cfg(windows)]
    if unsafe { libc::localtime_s(&mut tm, &t) } != 0 {
        return None;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = t;
        return None;
    }
    Some(tm)
}

fn format_tm(tm: &libc::tm) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let w = usize::try_from(tm.tm_wday).unwrap_or(0).min(6);
    let h = tm.tm_hour;
    let (h12, am) = match h {
        0 => (12, "AM"),
        1..=11 => (h, "AM"),
        12 => (12, "PM"),
        _ => (h - 12, "PM"),
    };
    format!(
        "{} {}/{} {}:{:02} {}",
        DAYS[w],
        tm.tm_mon + 1,
        tm.tm_mday,
        h12,
        tm.tm_min,
        am
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_fills_the_programme() {
        assert_eq!(program_progress(100, 200, 100), 0.0);
        assert!((program_progress(100, 200, 150) - 0.5).abs() < f32::EPSILON);
        assert_eq!(program_progress(100, 200, 250), 1.0);
        assert_eq!(program_progress(100, 100, 100), 0.0);
    }

    fn temp_dvr(name: &str) -> (Dvr, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("tvtunerlink-dvr-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (Dvr::open(dir.clone()), dir)
    }

    #[test]
    fn a_scheduled_recording_can_be_cancelled() {
        let (mut dvr, dir) = temp_dvr("cancel");
        let now = unix_now();
        dvr.schedule("7.1", "KTVU", "News", now + 3600, now + 7200, true)
            .unwrap();
        let id = dvr.slots()[0].id;
        assert_eq!(dvr.stop(id), None, "not running, nothing to stop");
        assert_eq!(dvr.cancel(id).as_deref(), Some("News"));
        assert!(dvr.slots().is_empty());
        // Gone from disk too, and the window is free again.
        assert!(Dvr::open(dir.clone()).slots().is_empty());
        dvr.schedule("7.1", "KTVU", "News", now + 3600, now + 7200, false)
            .unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stopping_a_recording_keeps_it_and_the_next_week() {
        let (mut dvr, dir) = temp_dvr("stop");
        let now = unix_now();
        dvr.schedule("7.1", "KTVU", "News", now, now + 3600, true)
            .unwrap();
        let id = dvr.slots()[0].id;
        // As the scheduler would when the capture starts.
        dvr.slots[0].state = RecState::Recording;
        assert_eq!(dvr.recording_on("7.1"), Some(id));
        assert_eq!(dvr.cancel(id), None, "running: stop it instead");
        assert_eq!(dvr.stop(id).as_deref(), Some("News"));
        assert_eq!(dvr.recording_on("7.1"), None);
        let done = dvr.slots().iter().find(|s| s.id == id).unwrap();
        assert_eq!(done.state, RecState::Done);
        assert!(
            dvr.slots()
                .iter()
                .any(|s| s.id != id && s.state == RecState::Scheduled),
            "next week is still set"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lengths_and_sizes_read_naturally() {
        assert_eq!(format_length(Duration::from_secs(245)), "4:05");
        assert_eq!(format_length(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(format_size(2_140_000_000), "2.1 GB");
        assert_eq!(format_size(850_000_000), "850 MB");
        assert_eq!(format_size(10), "1 MB");
        assert_eq!(format_size(180_400_000_000), "180 GB");
    }

    #[test]
    fn deleting_a_recording_removes_its_files_and_progress_is_kept() {
        let (mut dvr, dir) = temp_dvr("delete");
        let now = unix_now();
        dvr.schedule("7.1", "KTVU", "News", now, now + 3600, false)
            .unwrap();
        let id = dvr.slots()[0].id;
        assert!(dvr.delete(id).is_err(), "still scheduled");
        let ts = dir.join("recordings").join(format!("{id}.ts"));
        fs::write(&ts, b"x").unwrap();
        fs::write(ts.with_extension("idx"), b"x").unwrap();
        fs::write(ts.with_extension("json"), b"x").unwrap();
        dvr.slots[0].state = RecState::Done;
        dvr.slots[0].path = Some(ts.display().to_string());
        dvr.set_progress(id, Duration::from_secs(95), false);
        let reopened = Dvr::open(dir.clone());
        assert_eq!(reopened.slots()[0].resume_secs, 95);
        assert_eq!(reopened.slots()[0].channel_name, "KTVU");
        dvr.set_progress(id, Duration::from_secs(3000), true);
        assert_eq!(dvr.slots()[0].resume_secs, 0, "watched starts over");
        assert!(dvr.slots()[0].watched);
        assert_eq!(dvr.delete(id).as_deref(), Ok("News"));
        assert!(dvr.slots().is_empty());
        assert!(!ts.exists() && !ts.with_extension("idx").exists());
        assert!(!ts.with_extension("json").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn behind_is_minutes_and_seconds() {
        assert_eq!(format_behind(Duration::from_secs(65)), "1:05");
        assert_eq!(format_behind(Duration::from_secs(9)), "0:09");
    }
}
