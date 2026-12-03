//! On-disk MPEG-TS rewind buffer: one file per 10 s, deleted from the front.
//!
//! The tuner delivers in real time. Each [`SEGMENT`] is its own `NNNNNN.ts` in the
//! session directory. The 30-minute cap is the oldest file being removed, which works
//! on every filesystem. A punch inside one file does not: it can fail on FAT, exFAT,
//! a network drive, or a Windows append handle, and a failed punch would leave the
//! bytes in place with nothing reporting it.
//!
//! The reader follows the writer but stays [`LIVE_SLACK`] behind the newest bytes, so
//! a tuner burst is absorbed by the file instead of the audio ring. A seek steps on
//! the ingest timeline and lands on the preceding video keyframe, which can sit in
//! the middle of a file.
//! While paused, nothing is deleted: if the window hits the cap, ingest stops and
//! [`RingStatus::full`] is set. Below 1 GB free, the buffer also refuses to grow.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How far one Left/Right step moves when the stream has no keyframe index yet.
pub const SEGMENT: Duration = Duration::from_secs(10);
/// Default rewind cap.
pub const CAP: Duration = Duration::from_secs(30 * 60);
/// Don't grow the buffer if the disk would drop under this.
pub const MIN_FREE: u64 = 1024 * 1024 * 1024;
/// Live playback stays this far behind the newest byte, so a tuner hiccup lands in
/// the file instead of the audio device.
pub const LIVE_SLACK: Duration = Duration::from_millis(1500);
/// A keyframe older than this is not where Live opens. The readable edge is mid-GOP,
/// and a flushed decoder cannot show a picture until an I-frame.
const LIVE_KEY_WINDOW: Duration = Duration::from_secs(3);
/// Reader gives up when the live edge is silent this long (and ingest wasn't stopped
/// on purpose). Longer than the socket stall, so a slow disk doesn't look like a dead tuner.
const READ_STALL: Duration = Duration::from_secs(8);
/// How often the free-space check is allowed to hit the filesystem.
const FREE_CACHE: Duration = Duration::from_secs(1);
/// A read this close to the readable end is the live edge.
const LIVE_NEAR: u64 = 65_536;

/// What [`SharedRing::write`] did with the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStatus {
    /// Appended. The reader can see them once they are older than the live slack.
    Stored,
    /// Not written: the cap is full while paused, or the disk is under the free-space floor.
    /// The caller should keep the bytes and try again; don't drop them on the floor.
    Full,
}

/// A snapshot for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingStatus {
    pub paused: bool,
    /// Playing from behind the live edge (a seek that hasn't caught up).
    pub pinned: bool,
    pub full: bool,
    pub disk_low: bool,
    pub at_live: bool,
    /// How far behind the newest data the playhead is.
    pub behind: Duration,
    /// Approximate time stored (segment count × segment length).
    pub buffered: Duration,
    /// Files in the window.
    pub segments: usize,
}

/// Free bytes available for the ring, or `None` when it can't be asked.
pub type FreeSpace = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// How to cut and cap the ring. Tests pass a fake free-space answer and no slack.
pub struct RingOpts {
    pub segment: Duration,
    pub cap: Duration,
    pub min_free: u64,
    pub free: FreeSpace,
    /// How long the live edge may sit still before the reader reports the tuner gone.
    /// Restarted whenever a byte arrives.
    pub stall: Duration,
    /// How far behind the newest byte a sequential read stops. Zero in tests.
    pub slack: Duration,
}

impl RingOpts {
    /// 10 s files, 30 minutes, stop growing under 1 GB free, play 1.5 s behind live.
    pub fn standard() -> Self {
        Self {
            segment: SEGMENT,
            cap: CAP,
            min_free: MIN_FREE,
            free: Arc::new(disk_free),
            stall: READ_STALL,
            slack: LIVE_SLACK,
        }
    }

    /// No disk floor and no live slack, so a unit test doesn't wait or depend on the machine.
    pub fn testing(segment: Duration, cap: Duration) -> Self {
        Self {
            segment,
            cap,
            min_free: 0,
            free: Arc::new(|_| Some(u64::MAX)),
            stall: READ_STALL,
            slack: Duration::ZERO,
        }
    }
}

/// Where a new reader begins.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The start of this tune, even if a few segments were written before the reader
    /// was created.
    Oldest,
    /// [`Inner::cursor_off`].
    Cursor,
    /// The readable live edge (back to live, still behind the slack).
    Tail,
}

#[derive(Clone, Copy)]
struct Seg {
    id: u64,
    /// Session offset of the first byte.
    start: u64,
    len: u64,
}

/// Which elementary stream the video PID turned out to be. MPEG-2 slice start
/// codes overlap H.264 NAL types, so a stream is one or the other.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EsKind {
    Unknown,
    Mpeg2,
    H264,
}

/// A random-access packet. Seeks land on one of these, not on a file boundary.
#[derive(Clone, Copy)]
struct Access {
    pts_us: i64,
    /// Session offset of the TS packet.
    session: u64,
}

/// One write, so the reader can tell which bytes are still inside the live slack.
struct Stamp {
    end: u64,
    at: Instant,
}

struct Inner {
    dir: PathBuf,
    segment: Duration,
    slack: Duration,
    max_segs: usize,
    min_free: u64,
    free: FreeSpace,
    stall: Duration,
    segs: VecDeque<Seg>,
    /// Writer handle for the open tail file.
    file: Option<File>,
    /// Session offset of the next byte.
    len: u64,
    opened_at: Option<Instant>,
    next_id: u64,
    paused: bool,
    pinned: bool,
    full: bool,
    disk_low: bool,
    origin: Origin,
    /// Segment a segment-step seek lands on.
    cursor: u64,
    /// Session offset a reader or a seek starts at.
    cursor_off: u64,
    /// Segment the current reader is in. Eviction will not pass it.
    reading: Option<u64>,
    reading_session: u64,
    /// Bumped when the reader is replaced, so the previous reader stops.
    reader_gen: u64,
    closed: bool,
    keys: VecDeque<Access>,
    stamps: VecDeque<Stamp>,
    /// Video PID, learned from a PES stream id `0xE0`–`0xEF`.
    video_pid: Option<u16>,
    es_kind: EsKind,
    /// Last video PTS. A keyframe borrows this, not an audio PTS.
    last_video_pts_us: Option<i64>,
    /// Session offset of the current video PES (its payload-unit-start packet).
    pes_session: u64,
    /// Sequence header or H.264 SPS, if one was seen recently.
    header_session: Option<u64>,
    /// Tail of the video elementary stream so a start code can span packets.
    video_tail: Vec<u8>,
    /// Session offset of the packet that produced `video_tail`.
    video_tail_session: u64,
    /// Bytes of a TS packet split across writes. `scan_at` is the session offset of `scan[0]`.
    scan: Vec<u8>,
    scan_at: u64,
    free_at: Option<Instant>,
    free_bytes: Option<u64>,
}

struct Owner {
    inner: Mutex<Inner>,
    cv: Condvar,
    /// Mirrored out of the mutex so the player can poll it without taking the lock.
    paused_flag: Arc<AtomicBool>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Ok(g) = self.inner.get_mut() {
            let _ = fs::remove_dir_all(&g.dir);
        }
    }
}

/// Shared by the tuner writer and the player reader.
#[derive(Clone)]
pub struct SharedRing {
    owner: Arc<Owner>,
}

impl SharedRing {
    /// `dir` is created and removed when the last handle drops. Segments are
    /// `000001.ts`, `000002.ts`, … inside it.
    pub fn open(dir: impl Into<PathBuf>, opts: RingOpts) -> io::Result<Self> {
        if opts.segment.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "segment length is zero",
            ));
        }
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let max_segs = (opts.cap.as_secs().div_ceil(opts.segment.as_secs())).max(1) as usize;
        let inner = Inner {
            dir,
            segment: opts.segment,
            slack: opts.slack,
            max_segs,
            min_free: opts.min_free,
            free: opts.free,
            stall: opts.stall,
            segs: VecDeque::new(),
            file: None,
            len: 0,
            opened_at: None,
            next_id: 1,
            paused: false,
            pinned: false,
            full: false,
            disk_low: false,
            origin: Origin::Oldest,
            cursor: 0,
            cursor_off: 0,
            reading: None,
            reading_session: 0,
            reader_gen: 1,
            closed: false,
            keys: VecDeque::new(),
            stamps: VecDeque::new(),
            video_pid: None,
            es_kind: EsKind::Unknown,
            last_video_pts_us: None,
            pes_session: 0,
            header_session: None,
            video_tail: Vec::new(),
            video_tail_session: 0,
            scan: Vec::new(),
            scan_at: 0,
            free_at: None,
            free_bytes: None,
        };
        Ok(Self {
            owner: Arc::new(Owner {
                inner: Mutex::new(inner),
                cv: Condvar::new(),
                paused_flag: Arc::new(AtomicBool::new(false)),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.owner.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Append `data` as of `now` (tests pass a fake clock). [`WriteStatus::Full`] means
    /// the bytes were not stored.
    pub fn write(&self, data: &[u8], now: Instant) -> io::Result<WriteStatus> {
        if data.is_empty() {
            return Ok(WriteStatus::Stored);
        }
        let mut g = self.lock();
        if g.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "rewind buffer is closed",
            ));
        }
        if g.disk_blocked(now) {
            g.disk_low = true;
            g.full = true;
            return Ok(WriteStatus::Full);
        }
        let new_window = g
            .opened_at
            .is_none_or(|t| now.saturating_duration_since(t) >= g.segment);
        if new_window && g.opened_at.is_some() && !g.make_room() {
            g.full = true;
            return Ok(WriteStatus::Full);
        }
        if new_window {
            g.start_segment(now)?;
        }
        let at = g.len;
        g.write_all(data)?;
        g.stamp(now);
        g.index_bytes(data, at);
        g.full = false;
        g.disk_low = false;
        self.owner.cv.notify_all();
        Ok(WriteStatus::Stored)
    }

    pub fn set_paused(&self, on: bool) {
        let mut g = self.lock();
        g.paused = on;
        self.owner.paused_flag.store(on, Ordering::SeqCst);
        self.owner.cv.notify_all();
    }

    pub fn paused(&self) -> bool {
        self.lock().paused
    }

    /// The flag the player polls between packets.
    pub fn paused_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.owner.paused_flag)
    }

    /// Move the playhead by `delta` steps of [`SEGMENT`] from where playback is now.
    ///
    /// The step is on the ingest timeline, then snapped to a video keyframe when one
    /// exists. That keyframe can sit in the middle of a file. `None` when the position
    /// does not change.
    pub fn seek_by(&self, delta: i32) -> Option<u64> {
        if delta == 0 {
            return None;
        }
        let mut g = self.lock();
        if g.segs.is_empty() {
            return None;
        }
        let from = g.playhead_session();
        let target = g.time_step(from, delta)?;
        if target == from {
            return None;
        }
        g.land(target);
        self.owner.cv.notify_all();
        Some(target)
    }

    /// Move the playhead to `behind` before the readable edge, snapped to the
    /// preceding keyframe. A tiny `behind` opens on the live keyframe, the same
    /// landing as [`Self::jump_live`], and resumes. `None` when that is already
    /// where playback is.
    pub fn seek_behind(&self, behind: Duration) -> Option<u64> {
        let mut g = self.lock();
        if g.segs.is_empty() {
            return None;
        }
        let edge = g.readable_end(Instant::now());
        let floor = g.segs.front().map(|s| s.start).unwrap_or(0);
        let go_live = behind < Duration::from_millis(400);
        let target = if go_live {
            g.live_open(edge)
        } else {
            let edge_at = g.arrived_at(edge)?;
            let when = edge_at.checked_sub(behind).unwrap_or(edge_at);
            // session_at can return the next write, which starts after `when`.
            // The preceding keyframe is the newest one written at or before then.
            let sessions: Vec<u64> = g
                .keys
                .iter()
                .rev()
                .map(|k| k.session)
                .filter(|s| *s >= floor && *s <= edge)
                .collect();
            sessions
                .into_iter()
                .find(|s| g.arrived_at(*s).is_some_and(|at| at <= when))
                .unwrap_or_else(|| g.session_at(when).clamp(floor, edge))
        };
        if target == g.playhead_session() && (go_live || g.pinned) {
            return None;
        }
        if go_live {
            g.paused = false;
            self.owner.paused_flag.store(false, Ordering::SeqCst);
            g.pinned = false;
            g.origin = Origin::Tail;
            if let Some(tail) = g.segs.back().map(|s| s.id) {
                g.cursor = tail;
            }
            g.cursor_off = target;
            g.reading = Some(g.cursor);
            g.reading_session = target;
        } else {
            g.land(target);
        }
        self.owner.cv.notify_all();
        Some(target)
    }

    /// Where a reader or an in-player seek should start after [`Self::seek_by`] or
    /// [`Self::jump_live`].
    pub fn playhead(&self) -> u64 {
        let g = self.lock();
        match g.origin {
            Origin::Cursor => g.cursor_off,
            Origin::Tail => g.readable_end(Instant::now()),
            Origin::Oldest => g.segs.front().map(|s| s.start).unwrap_or(0),
        }
    }

    /// Clear pause and move to the newest keyframe inside the readable edge.
    /// `Some(offset)` when the player has to seek there. `None` when playback is
    /// already live: the edge itself is mid-GOP, and opening there after a flush
    /// leaves the picture where the rewind stopped.
    pub fn jump_live(&self) -> Option<u64> {
        let mut g = self.lock();
        let tail = g.segs.back().map(|s| s.id);
        let edge = g.readable_end(Instant::now());
        // The pin is not enough. A size probe seeks to the write head and used to
        // clear it, so the button thought playback was already live while the
        // picture was still ten seconds back.
        let behind = g.playhead_session().saturating_add(LIVE_NEAR) < edge;
        let restart = match tail {
            // Already following the tail: Live is a no-op, not another seek.
            Some(tail) => behind || g.pinned || g.cursor != tail || g.origin == Origin::Cursor,
            None => false,
        };
        g.paused = false;
        self.owner.paused_flag.store(false, Ordering::SeqCst);
        if !restart {
            self.owner.cv.notify_all();
            return None;
        }
        g.pinned = false;
        g.origin = Origin::Tail;
        if let Some(tail) = tail {
            g.cursor = tail;
        }
        let at = g.live_open(edge);
        g.cursor_off = at;
        // The next ±10 s is from live, not from the rewind spot we just left.
        // `reading` stays put until the reader actually seeks, so the file it still
        // has open is not deleted out from under it.
        g.reading_session = at;
        self.owner.cv.notify_all();
        Some(at)
    }

    pub fn status(&self) -> RingStatus {
        let g = self.lock();
        let tail = g.segs.back().map(|s| s.id);
        let behind = g.behind();
        RingStatus {
            paused: g.paused,
            pinned: g.pinned,
            full: g.full,
            disk_low: g.disk_low,
            at_live: !g.paused && !g.pinned && tail.is_some_and(|id| id == g.cursor),
            behind,
            buffered: g.segment * g.segs.len() as u32,
            segments: g.segs.len(),
        }
    }

    /// A reader. Created while the file is still empty, it starts at the first byte
    /// written. After a seek it starts at that offset; after Live, at the readable edge.
    pub fn reader(&self, cancel: Arc<AtomicBool>) -> RingReader {
        let g = self.lock();
        RingReader {
            owner: Arc::clone(&self.owner),
            cancel,
            epoch: g.reader_gen,
            stall: g.stall,
            origin: g.origin,
            dir: g.dir.clone(),
            pos: 0,
            positioned: false,
            file: None,
            open_id: None,
            idle: None,
            wake: None,
            armed: None,
        }
    }

    pub fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        // Dropping the writer hands the tail to the kernel. The reader has its own
        // handle; an fsync here would only stall the thread that closed it.
        g.file.take();
        self.owner.cv.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Block until data, a seek, pause, or `timeout`. Used when ingest is held at the cap.
    pub fn wait(&self, timeout: Duration) {
        let g = self.lock();
        let _ = self.owner.cv.wait_timeout(g, timeout);
    }
}

impl Inner {
    fn disk_blocked(&mut self, now: Instant) -> bool {
        if self.min_free == 0 {
            return false;
        }
        let stale = self
            .free_at
            .is_none_or(|t| now.saturating_duration_since(t) >= FREE_CACHE);
        if stale {
            let n = (self.free)(&self.dir);
            self.free_at = Some(now);
            self.free_bytes = n;
        }
        // Unknown free space keeps growing: refusing forever would stop the tuner.
        self.free_bytes.is_some_and(|n| n < self.min_free)
    }

    fn make_room(&mut self) -> bool {
        while self.segs.len() >= self.max_segs {
            if !self.evict_oldest() {
                return false;
            }
        }
        true
    }

    fn evict_oldest(&mut self) -> bool {
        // Keep the open tail, and while paused keep the whole window (don't forget
        // the spot the user is sitting on). A seek pins everything from the cursor on.
        if self.segs.len() <= 1 || self.paused {
            return false;
        }
        let id = self.segs[0].id;
        if self.reading == Some(id) {
            return false;
        }
        if self.pinned && id >= self.cursor {
            return false;
        }
        let seg = self.segs.pop_front().expect("len checked");
        let path = seg_path(&self.dir, seg.id);
        if let Err(e) = fs::remove_file(&path) {
            // The index no longer serves the file. The session directory is removed
            // when the ring drops, so an orphan here does not outlive the tune.
            log::warn!("couldn't delete {}: {e}", path.display());
        }
        let floor = self.segs.front().map(|s| s.start).unwrap_or(0);
        self.keys.retain(|k| k.session >= floor);
        while self.stamps.front().is_some_and(|s| s.end < floor) {
            self.stamps.pop_front();
        }
        true
    }

    fn start_segment(&mut self, now: Instant) -> io::Result<()> {
        self.file.take();
        let id = self.next_id;
        self.next_id += 1;
        let path = seg_path(&self.dir, id);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.file = Some(file);
        self.segs.push_back(Seg {
            id,
            start: self.len,
            len: 0,
        });
        self.opened_at = Some(now);
        if !self.pinned {
            self.cursor = id;
        }
        Ok(())
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("no buffer file"))?;
        file.write_all(data)?;
        self.len += data.len() as u64;
        if let Some(seg) = self.segs.back_mut() {
            seg.len += data.len() as u64;
        }
        Ok(())
    }

    fn stamp(&mut self, now: Instant) {
        self.stamps.push_back(Stamp {
            end: self.len,
            at: now,
        });
        let floor = self.segs.front().map(|s| s.start).unwrap_or(0);
        while self.stamps.len() > 1 && self.stamps[1].end <= floor {
            self.stamps.pop_front();
        }
    }

    /// Latest session offset a sequential read may return. Bytes newer than the slack
    /// stay in the file until they age out, which is what absorbs a tuner burst.
    fn readable_end(&self, now: Instant) -> u64 {
        if self.closed || self.slack.is_zero() {
            return self.len;
        }
        let Some(limit) = now.checked_sub(self.slack) else {
            return 0;
        };
        self.stamps
            .iter()
            .rev()
            .find(|s| s.at <= limit)
            .map(|s| s.end)
            .unwrap_or(0)
    }

    fn index_bytes(&mut self, data: &[u8], session_base: u64) {
        if self.scan.is_empty() {
            self.scan_at = session_base;
        }
        self.scan.extend_from_slice(data);
        self.drain_packets();
    }

    fn drain_packets(&mut self) {
        loop {
            if self.scan.is_empty() {
                return;
            }
            if self.scan[0] != 0x47 {
                match self.scan.iter().position(|b| *b == 0x47) {
                    Some(i) if i > 0 => {
                        self.scan.drain(..i);
                        self.scan_at += i as u64;
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        let n = self.scan.len();
                        self.scan.clear();
                        self.scan_at += n as u64;
                        return;
                    }
                }
            }
            if self.scan.len() < 188 {
                return;
            }
            // A second sync byte confirms the alignment. Without it, wait for more
            // unless this is all we have of a single packet.
            if self.scan.len() >= 376 && self.scan[188] != 0x47 {
                self.scan.drain(..1);
                self.scan_at += 1;
                continue;
            }
            let at = self.scan_at;
            let pkt: Vec<u8> = self.scan.drain(..188).collect();
            self.scan_at += 188;
            self.note_packet(&pkt, at);
        }
    }

    fn note_packet(&mut self, pkt: &[u8], session: u64) {
        if pkt.len() < 4 || pkt[0] != 0x47 {
            return;
        }
        let pid = (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2]);
        let pusi = pkt[1] & 0x40 != 0;
        let afc = (pkt[3] >> 4) & 0b11;
        let mut off = 4usize;
        let mut random = false;
        if afc == 2 || afc == 3 {
            if pkt.len() < 5 {
                return;
            }
            let afl = pkt[4] as usize;
            if pkt.len() < 5 + afl {
                return;
            }
            if afl > 0 && pkt[5] & 0x40 != 0 {
                random = true;
            }
            off = 5 + afl;
        }
        if afc == 1 || afc == 3 {
            let payload = &pkt[off..];
            if pusi {
                if let Some((sid, pts, es)) = pes_es(payload)
                    && (0xE0..=0xEF).contains(&sid)
                {
                    if self.video_pid.is_none() {
                        self.video_pid = Some(pid);
                    }
                    if self.video_pid == Some(pid) {
                        self.pes_session = session;
                        if let Some(pts) = pts {
                            self.last_video_pts_us = Some(pts_to_us(pts));
                        }
                        self.feed_video(es, session);
                    }
                }
            } else if self.video_pid == Some(pid) {
                self.feed_video(payload, session);
            }
        }
        // The random-access bit is one signal. The elementary stream is the other,
        // and `feed_video` already recorded it. Either way the PTS is the video one.
        if random && self.video_pid == Some(pid) {
            self.push_key(self.access_at(session));
        }
    }

    /// Where a seek should open so the demuxer sees a whole PES, including a
    /// sequence header that sits a few packets before the picture.
    fn access_at(&self, picture: u64) -> u64 {
        let mut at = if self.pes_session <= picture {
            self.pes_session
        } else {
            picture
        };
        if let Some(h) = self.header_session
            && h <= picture
            && picture - h <= 8 * 1024
        {
            at = at.min(h);
        }
        at
    }

    /// Scan video elementary stream for an MPEG-2 I-picture or an H.264 IDR.
    fn feed_video(&mut self, es: &[u8], packet_session: u64) {
        if es.is_empty() && self.video_tail.is_empty() {
            return;
        }
        let mut buf = std::mem::take(&mut self.video_tail);
        let tail_len = buf.len();
        let tail_session = self.video_tail_session;
        buf.extend_from_slice(es);
        let mut i = 0;
        while i + 3 < buf.len() {
            if buf[i] != 0 || buf[i + 1] != 0 || buf[i + 2] != 1 {
                i += 1;
                continue;
            }
            let marker = buf[i + 3];
            let session = if i < tail_len {
                tail_session
            } else {
                packet_session
            };
            if marker == 0x00 && self.es_kind != EsKind::H264 {
                // MPEG-2 picture header: need the coding type two bytes later.
                if i + 5 >= buf.len() {
                    break;
                }
                let coding = (buf[i + 5] >> 3) & 0x07;
                if matches!(coding, 1..=3) {
                    self.es_kind = EsKind::Mpeg2;
                    if coding == 1 {
                        self.push_key(self.access_at(session));
                    }
                }
                i += 4;
                continue;
            }
            if matches!(marker, 0xB3 | 0xB8) && self.es_kind != EsKind::H264 {
                self.es_kind = EsKind::Mpeg2;
                self.header_session = Some(session);
                i += 4;
                continue;
            }
            // H.264: forbidden bit clear. SPS (7) is a header; IDR (5) is the picture.
            // Skipped once the stream is MPEG-2, whose slice start codes share those bits.
            if self.es_kind != EsKind::Mpeg2 && marker & 0x80 == 0 {
                let nal = marker & 0x1f;
                if nal == 7 {
                    self.es_kind = EsKind::H264;
                    self.header_session = Some(session);
                } else if nal == 5 {
                    self.es_kind = EsKind::H264;
                    self.push_key(self.access_at(session));
                }
            }
            i += 3;
        }
        let keep_from = if i < buf.len() {
            i
        } else {
            buf.len().saturating_sub(8)
        };
        self.video_tail_session = if keep_from < tail_len {
            tail_session
        } else {
            packet_session
        };
        self.video_tail = buf[keep_from..].to_vec();
    }

    fn push_key(&mut self, session: u64) {
        let Some(pts_us) = self.last_video_pts_us else {
            return;
        };
        if self.keys.back().is_some_and(|k| k.session == session) {
            return;
        }
        if self.segs.iter().rev().any(|s| s.start <= session) {
            self.keys.push_back(Access { pts_us, session });
        }
    }

    /// Where ±10 s is measured from. The reader's position once it has one, so a
    /// later step follows playback instead of the previous landing spot.
    fn playhead_session(&self) -> u64 {
        if self.reading.is_some() {
            self.reading_session
        } else if self.origin == Origin::Cursor || self.pinned {
            self.cursor_off
        } else {
            self.readable_end(Instant::now())
        }
    }

    /// When the byte at `session` was written. The live edge (`session == len`) is
    /// the time of the last write.
    fn arrived_at(&self, session: u64) -> Option<Instant> {
        for s in &self.stamps {
            if session < s.end {
                return Some(s.at);
            }
        }
        self.stamps.back().map(|s| s.at)
    }

    /// First byte of the write that contains `when`, or the live edge when `when`
    /// is still in the future. Evicted bytes clamp to the oldest file.
    fn session_at(&self, when: Instant) -> u64 {
        let floor = self.segs.front().map(|s| s.start).unwrap_or(0);
        let mut prev = floor;
        for s in &self.stamps {
            if s.end <= floor {
                continue;
            }
            if s.at >= when {
                return prev;
            }
            prev = s.end;
        }
        prev.max(floor)
    }

    fn pts_at(&self, session: u64) -> Option<i64> {
        self.keys
            .iter()
            .rev()
            .find(|k| k.session <= session)
            .map(|k| k.pts_us)
    }

    fn behind(&self) -> Duration {
        let cur = self.playhead_session();
        let end = self.readable_end(Instant::now());
        if let (Some(newest), Some(here)) = (self.pts_at(end), self.pts_at(cur))
            && newest > here
        {
            return Duration::from_micros((newest - here) as u64);
        }
        if let (Some(newest), Some(here)) = (self.arrived_at(end), self.arrived_at(cur))
            && newest > here
        {
            return newest.saturating_duration_since(here);
        }
        Duration::ZERO
    }

    /// `delta` segment-lengths before or after `from`, snapped to a keyframe.
    fn time_step(&self, from: u64, delta: i32) -> Option<u64> {
        let from_time = self.arrived_at(from)?;
        let step = self.segment.saturating_mul(delta.unsigned_abs());
        let floor = self.segs.front().map(|s| s.start).unwrap_or(0);
        let byte = if delta < 0 {
            match from_time.checked_sub(step) {
                Some(when) => self.session_at(when),
                None => floor,
            }
        } else {
            let when = from_time.checked_add(step).unwrap_or(from_time);
            self.session_at(when)
        };
        let byte = byte.max(floor);
        Some(self.snap_keyframe(byte, delta))
    }

    /// Newest keyframe at or before `edge`, when that picture is still recent.
    /// Otherwise the edge itself: there is no I-frame a flushed decoder can open on.
    fn live_open(&self, edge: u64) -> u64 {
        let Some(key) = self.keys.iter().rev().find(|k| k.session <= edge) else {
            return edge;
        };
        match (self.arrived_at(key.session), self.arrived_at(edge)) {
            (Some(key_at), Some(edge_at))
                if edge_at.saturating_duration_since(key_at) <= LIVE_KEY_WINDOW =>
            {
                key.session
            }
            (Some(_), Some(_)) => edge,
            _ => key.session,
        }
    }

    /// Preceding keyframe for a step back, following keyframe for a step forward.
    /// With no index, the timeline byte itself: the decoder waits for the next I-frame.
    fn snap_keyframe(&self, byte: u64, delta: i32) -> u64 {
        let floor = self.segs.front().map(|s| s.start).unwrap_or(0);
        if self.keys.is_empty() {
            return byte;
        }
        if delta < 0 {
            self.keys
                .iter()
                .rev()
                .find(|k| k.session <= byte && k.session >= floor)
                .map(|k| k.session)
                .unwrap_or(byte)
        } else {
            self.keys
                .iter()
                .find(|k| k.session >= byte && k.session >= floor)
                .map(|k| k.session)
                .unwrap_or(byte)
        }
    }

    fn land(&mut self, session: u64) {
        let end = self.readable_end(Instant::now());
        self.cursor_off = session;
        if let Some(seg) = self.segs.iter().rev().find(|s| s.start <= session) {
            self.cursor = seg.id;
        }
        // Anywhere short of the readable edge is a rewind, even when the whole
        // window is smaller than a single read.
        self.pinned = session < end;
        self.origin = if self.pinned {
            Origin::Cursor
        } else {
            Origin::Tail
        };
        self.reading = Some(self.cursor);
        self.reading_session = session;
    }
}

fn seg_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:06}.ts"))
}

fn pts_to_us(pts90: i64) -> i64 {
    pts90.saturating_mul(1_000_000) / 90_000
}

/// PES stream id, PTS in 90 kHz ticks, and the elementary stream that follows the header.
fn pes_es(payload: &[u8]) -> Option<(u8, Option<i64>, &[u8])> {
    if payload.len() < 6 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
        return None;
    }
    let sid = payload[3];
    // Video, audio, and private_stream_1 carry the optional PES header.
    let has_ext = (0xC0..=0xEF).contains(&sid) || sid == 0xBD;
    if !has_ext || payload.len() < 9 {
        return Some((sid, None, &[]));
    }
    let es_off = 9 + payload[8] as usize;
    if payload.len() < es_off {
        return Some((sid, None, &[]));
    }
    Some((sid, pes_pts(payload), &payload[es_off..]))
}

/// PTS from a PES header, in 90 kHz ticks. `None` when this payload isn't a PES with a PTS.
fn pes_pts(payload: &[u8]) -> Option<i64> {
    if payload.len() < 14 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
        return None;
    }
    if payload[7] & 0x80 == 0 {
        return None;
    }
    let p = &payload[9..14];
    Some(
        ((i64::from(p[0]) & 0x0e) << 29)
            | (i64::from(p[1]) << 22)
            | ((i64::from(p[2]) & 0xfe) << 14)
            | (i64::from(p[3]) << 7)
            | ((i64::from(p[4]) & 0xfe) >> 1),
    )
}

enum Pull {
    Bytes(usize),
    Eof,
    Wait,
}

/// `Read` + `Seek` over the segment files, in session order, blocking at the live slack.
pub struct RingReader {
    owner: Arc<Owner>,
    cancel: Arc<AtomicBool>,
    epoch: u64,
    stall: Duration,
    origin: Origin,
    dir: PathBuf,
    pos: u64,
    positioned: bool,
    file: Option<File>,
    open_id: Option<u64>,
    idle: Option<Instant>,
    /// Set by the player while a seek is waiting. Checked only once `armed` is set,
    /// so the demuxer's probe is not aborted by a seek that arrives while it opens.
    wake: Option<Arc<AtomicBool>>,
    armed: Option<Arc<AtomicBool>>,
}

impl RingReader {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.owner.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The demuxer calls this with the flags it raises once the stream is open.
    pub fn watch_seek(&mut self, wake: Arc<AtomicBool>, armed: Arc<AtomicBool>) {
        self.wake = Some(wake);
        self.armed = Some(armed);
    }

    fn seek_pending(&self) -> bool {
        self.armed
            .as_ref()
            .is_some_and(|a| a.load(Ordering::SeqCst))
            && self.wake.as_ref().is_some_and(|w| w.load(Ordering::SeqCst))
    }

    /// `true` when this reader should return end-of-stream. A replaced reader waits
    /// for cancel so the end is not reported as "the broadcast ended" (which would retune).
    fn finish(&self) -> bool {
        let cancel = Arc::clone(&self.cancel);
        let replaced = self.lock().reader_gen != self.epoch;
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        if !replaced {
            return false;
        }
        while !cancel.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    fn place(&mut self) {
        if self.positioned {
            let start = self.lock().segs.front().map(|s| s.start).unwrap_or(0);
            if self.pos < start {
                self.pos = start;
                self.file = None;
                self.open_id = None;
            }
            return;
        }
        let pos = {
            let g = self.lock();
            match self.origin {
                Origin::Oldest => g.segs.front().map(|s| s.start).unwrap_or(0),
                Origin::Tail => g.readable_end(Instant::now()),
                Origin::Cursor => g.cursor_off,
            }
        };
        self.pos = pos;
        self.positioned = true;
    }

    fn note(&mut self) {
        let pos = self.pos;
        let epoch = self.epoch;
        let mut g = self.lock();
        if g.reader_gen != epoch {
            return;
        }
        g.reading_session = pos;
        g.reading = g.segs.iter().rev().find(|s| s.start <= pos).map(|s| s.id);
        let end = g.readable_end(Instant::now());
        let tail = g.segs.back().map(|s| s.id);
        // Caught the readable edge: the label can say Live again. A seek inside the
        // slack still counts, because that slack is where live playback sits.
        if g.reading == tail && pos + LIVE_NEAR >= end && !g.paused {
            g.pinned = false;
            g.origin = Origin::Tail;
            if let Some(id) = tail {
                g.cursor = id;
            }
            g.cursor_off = end;
        }
    }

    fn pull(&mut self, buf: &mut [u8]) -> io::Result<Pull> {
        self.place();
        loop {
            if self.seek_pending() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "seek"));
            }
            let view = {
                let g = self.lock();
                let end = g.readable_end(Instant::now());
                let seg = g.segs.iter().rev().find(|s| s.start <= self.pos).copied();
                (end, seg, g.closed, g.len)
            };
            let (end, seg, closed, len) = view;
            let Some(seg) = seg else {
                return Ok(if closed { Pull::Eof } else { Pull::Wait });
            };
            if self.pos >= seg.start + seg.len {
                let next = {
                    let g = self.lock();
                    g.segs.iter().find(|s| s.start > seg.start).map(|s| s.start)
                };
                if let Some(start) = next {
                    if self.pos < start {
                        self.pos = start;
                    }
                    self.file = None;
                    self.open_id = None;
                    continue;
                }
                if closed && self.pos >= len {
                    return Ok(Pull::Eof);
                }
                return Ok(Pull::Wait);
            }
            if self.pos >= end && !(closed && self.pos >= len) {
                return Ok(Pull::Wait);
            }
            self.open_at(&seg)?;
            let n = match self.file.as_mut().expect("just opened").read(buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n > 0 {
                self.pos += n as u64;
                return Ok(Pull::Bytes(n));
            }
            let grown = {
                let g = self.lock();
                g.segs
                    .iter()
                    .find(|s| s.id == seg.id)
                    .map(|s| s.len)
                    .unwrap_or(seg.len)
            };
            if self.pos < seg.start + grown {
                // Windows does not always show an append on the handle that was open
                // before it. Reopen on the next pull; don't spin if it is still short.
                self.file = None;
                self.open_id = None;
            }
            if closed && self.pos >= len {
                return Ok(Pull::Eof);
            }
            return Ok(Pull::Wait);
        }
    }

    fn open_at(&mut self, seg: &Seg) -> io::Result<()> {
        if self.open_id == Some(seg.id) && self.file.is_some() {
            return Ok(());
        }
        let mut file = File::open(seg_path(&self.dir, seg.id))?;
        file.seek(SeekFrom::Start(self.pos.saturating_sub(seg.start)))?;
        self.file = Some(file);
        self.open_id = Some(seg.id);
        self.idle = None;
        Ok(())
    }

    /// Wait until a byte is readable, a seek arrives, or the stall timer fires.
    /// The length check and the wait share the lock, so a write in between cannot
    /// be missed for the whole timeout.
    fn block(&mut self) -> io::Result<()> {
        let cancel = Arc::clone(&self.cancel);
        let wake = self.wake.clone();
        let armed = self.armed.clone();
        let epoch = self.epoch;
        let stall = self.stall;
        let pos = self.pos;
        let mut idle = self.idle;
        let mut g = self.lock();
        let result = loop {
            let seek = armed.as_ref().is_some_and(|a| a.load(Ordering::SeqCst))
                && wake.as_ref().is_some_and(|w| w.load(Ordering::SeqCst));
            if seek {
                break Err(io::Error::new(io::ErrorKind::Interrupted, "seek"));
            }
            if cancel.load(Ordering::Relaxed) || g.reader_gen != epoch {
                break Ok(());
            }
            let end = g.readable_end(Instant::now());
            if pos < end {
                break Ok(());
            }
            let floor = g.segs.front().map(|s| s.start).unwrap_or(0);
            if pos < floor {
                break Ok(());
            }
            if g.closed && pos >= g.len {
                break Ok(());
            }
            if g.len > end || g.paused || g.full || g.disk_low {
                // Young bytes, or ingest is holding on purpose: the tuner is not gone.
                idle = None;
            } else {
                let started = *idle.get_or_insert_with(Instant::now);
                if started.elapsed() >= stall {
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "no data from the tuner",
                    ));
                }
            }
            g = self
                .owner
                .cv
                .wait_timeout(g, Duration::from_millis(200))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        drop(g);
        self.idle = idle;
        result
    }
}

impl Read for RingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.finish() {
                return Ok(0);
            }
            if self.seek_pending() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "seek"));
            }
            match self.pull(buf)? {
                Pull::Bytes(n) => {
                    self.idle = None;
                    self.note();
                    return Ok(n);
                }
                Pull::Eof => return Ok(0),
                Pull::Wait => self.block()?,
            }
        }
    }
}

impl Seek for RingReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let (len, floor) = {
            let g = self.lock();
            (g.len, g.segs.front().map(|s| s.start).unwrap_or(0))
        };
        let cur = if self.positioned { self.pos } else { 0 };
        let raw = match pos {
            SeekFrom::Start(n) => n,
            SeekFrom::Current(d) => add_off(cur, d)?,
            SeekFrom::End(d) => add_off(len, d)?,
        };
        self.pos = raw.max(floor);
        self.positioned = true;
        self.file = None;
        self.open_id = None;
        self.idle = None;
        // `SeekFrom::End` is how the demuxer asks for the file size. That lands on
        // the write head, past the readable edge, and the caller seeks back at
        // once. Noting it would clear the rewind pin and make Live a no-op.
        if !matches!(pos, SeekFrom::End(_)) {
            self.note();
        }
        Ok(self.pos)
    }
}

fn add_off(base: u64, delta: i64) -> io::Result<u64> {
    if delta >= 0 {
        base.checked_add(delta as u64)
    } else {
        base.checked_sub(delta.unsigned_abs())
    }
    .ok_or_else(|| io::Error::other("seek out of range"))
}

/// Free bytes on the volume holding `path` (the directory must exist). `None` if it
/// can't be asked — the ring then keeps growing rather than refusing forever.
pub fn disk_free(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        let fr = if st.f_frsize == 0 {
            st.f_bsize
        } else {
            st.f_frsize
        };
        Some((st.f_bavail as u64).saturating_mul(fr as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut free = 0u64;
        let ok = unsafe {
            windows_free(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { None } else { Some(free) }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        dir: *const u16,
        free_to_caller: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
}

#[cfg(windows)]
unsafe fn windows_free(
    dir: *const u16,
    free_to_caller: *mut u64,
    total: *mut u64,
    total_free: *mut u64,
) -> i32 {
    unsafe { GetDiskFreeSpaceExW(dir, free_to_caller, total, total_free) }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;

    fn scratch() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let id = N.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("tvtunerlink-ring-{}-{id}", std::process::id()))
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn read_all(ring: &SharedRing, cancel: &Arc<AtomicBool>) -> Vec<u8> {
        let mut r = ring.reader(Arc::clone(cancel));
        let mut out = Vec::new();
        // close() is what turns the live edge into EOF for the test.
        r.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn a_reader_that_arrived_before_any_bytes_sees_every_segment() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut reader = ring.reader(Arc::clone(&cancel));
        let ring2 = ring.clone();
        let worker = std::thread::spawn(move || {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).unwrap();
            out
        });
        let t0 = Instant::now();
        ring2.write(b"AAA", t0).unwrap();
        ring2.write(b"BBB", t0 + Duration::from_secs(10)).unwrap();
        assert_eq!(ring2.status().segments, 2);
        ring2.close();
        assert_eq!(worker.join().unwrap(), b"AAABBB");
    }

    #[test]
    fn each_window_is_its_own_file() {
        let dir = scratch();
        let ring = SharedRing::open(
            &dir,
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(b"AAA", t0).unwrap();
        ring.write(b"BBB", t0 + Duration::from_secs(10)).unwrap();
        ring.write(b"CCC", t0 + Duration::from_secs(20)).unwrap();
        assert_eq!(names(&dir), ["000001.ts", "000002.ts", "000003.ts"]);
        assert_eq!(ring.status().segments, 3);
    }

    #[test]
    fn the_cap_deletes_the_oldest_file() {
        let dir = scratch();
        let ring = SharedRing::open(
            &dir,
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(20)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(b"AAA", t0).unwrap();
        ring.write(b"BBB", t0 + Duration::from_secs(10)).unwrap();
        ring.write(b"CCC", t0 + Duration::from_secs(20)).unwrap();
        let st = ring.status();
        assert_eq!(st.segments, 2, "30 s of writes into a 20 s cap");
        assert!(!st.full);
        assert_eq!(names(&dir), ["000002.ts", "000003.ts"]);
        ring.seek_by(-10);
        ring.close();
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(read_all(&ring, &cancel), b"BBBCCC");
    }

    #[test]
    fn pause_does_not_overwrite_the_paused_spot() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(20)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(b"AAA", t0).unwrap();
        ring.write(b"BBB", t0 + Duration::from_secs(10)).unwrap();
        ring.set_paused(true);
        assert_eq!(
            ring.write(b"CCC", t0 + Duration::from_secs(20)).unwrap(),
            WriteStatus::Full
        );
        let st = ring.status();
        assert!(st.full && st.paused);
        assert_eq!(st.segments, 2);
        ring.set_paused(false);
        // Room again: the next window may drop the oldest file, but the bytes we
        // refused are absent.
        ring.seek_by(-10);
        ring.close();
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(read_all(&ring, &cancel), b"AAABBB");
    }

    #[test]
    fn a_full_disk_refuses_to_grow() {
        let opts = RingOpts {
            segment: Duration::from_secs(10),
            cap: Duration::from_secs(60),
            min_free: 1_000,
            free: Arc::new(|_| Some(0)),
            stall: READ_STALL,
            slack: Duration::ZERO,
        };
        let ring = SharedRing::open(scratch(), opts).unwrap();
        assert_eq!(
            ring.write(b"AAA", Instant::now()).unwrap(),
            WriteStatus::Full
        );
        assert!(ring.status().disk_low);
        assert_eq!(ring.status().segments, 0);
    }

    #[test]
    fn seek_and_jump_live_report_whether_to_reopen() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(b"A", t0).unwrap();
        ring.write(b"B", t0 + Duration::from_secs(10)).unwrap();
        ring.write(b"C", t0 + Duration::from_secs(20)).unwrap();
        assert!(ring.seek_by(-1).is_some());
        assert!(ring.status().pinned);
        assert_eq!(ring.status().behind, Duration::from_secs(10));
        assert!(ring.seek_by(0).is_none());
        assert!(ring.jump_live().is_some());
        assert!(ring.status().at_live);
        assert!(ring.jump_live().is_none());
    }

    #[test]
    fn catching_the_live_edge_keeps_delivering_past_the_stall() {
        // The reader catches the writer between chunks. That used to start the stall
        // timer once and leave it running, so a healthy stream died after one stall.
        let opts = RingOpts {
            segment: Duration::from_secs(60),
            cap: Duration::from_secs(120),
            min_free: 0,
            free: Arc::new(|_| Some(u64::MAX)),
            stall: Duration::from_millis(300),
            slack: Duration::ZERO,
        };
        let ring = SharedRing::open(scratch(), opts).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let reading = ring.clone();
        let cancel2 = Arc::clone(&cancel);
        let worker = std::thread::spawn(move || {
            let mut reader = reading.reader(cancel2);
            let mut out = Vec::new();
            let mut buf = [0u8; 64];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(e) => return Err(e.to_string()),
                }
            }
            Ok(out)
        });
        let mut expected = Vec::new();
        for i in 0..20u8 {
            expected.push(i);
            ring.write(&[i], Instant::now()).unwrap();
            std::thread::sleep(Duration::from_millis(40));
        }
        ring.close();
        assert_eq!(worker.join().unwrap().unwrap(), expected);
    }

    #[test]
    fn a_silent_live_edge_times_out() {
        let opts = RingOpts {
            segment: Duration::from_secs(60),
            cap: Duration::from_secs(120),
            min_free: 0,
            free: Arc::new(|_| Some(u64::MAX)),
            stall: Duration::from_millis(200),
            slack: Duration::ZERO,
        };
        let ring = SharedRing::open(scratch(), opts).unwrap();
        ring.write(b"A", Instant::now()).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut reader = ring.reader(cancel);
        let mut buf = [0u8; 8];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_write_while_the_reader_waits_is_not_stuck_for_the_poll() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(60), Duration::from_secs(120)),
        )
        .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let reading = ring.clone();
        let worker = std::thread::spawn(move || {
            let mut reader = reading.reader(cancel);
            let mut buf = [0u8; 4];
            let started = Instant::now();
            let n = reader.read(&mut buf).unwrap();
            (n, buf[0], started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        let wrote = Instant::now();
        ring.write(b"Q", Instant::now()).unwrap();
        let (n, byte, _) = worker.join().unwrap();
        assert_eq!((n, byte), (1, b'Q'));
        assert!(
            wrote.elapsed() < Duration::from_millis(150),
            "waited {:?}",
            wrote.elapsed()
        );
    }

    #[test]
    fn the_reader_does_not_see_bytes_inside_the_live_slack() {
        let mut opts = RingOpts::testing(Duration::from_secs(60), Duration::from_secs(120));
        opts.slack = Duration::from_millis(400);
        let ring = SharedRing::open(scratch(), opts).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let reading = ring.clone();
        let got = Arc::new(Mutex::new(Vec::new()));
        let got2 = Arc::clone(&got);
        let worker = std::thread::spawn(move || {
            let mut reader = reading.reader(cancel);
            let mut buf = [0u8; 4];
            let n = reader.read(&mut buf).unwrap();
            got2.lock().unwrap().extend_from_slice(&buf[..n]);
        });
        ring.write(b"Z", Instant::now()).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            got.lock().unwrap().is_empty(),
            "a byte younger than the slack was readable"
        );
        worker.join().unwrap();
        assert_eq!(got.lock().unwrap().as_slice(), b"Z");
    }

    #[test]
    fn a_step_back_lands_on_the_preceding_keyframe() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_key(0, b'A'), t0).unwrap();
        ring.write(&ts_key(10 * 90_000, b'B'), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&ts_key(20 * 90_000, b'C'), t0 + Duration::from_secs(20))
            .unwrap();
        let at = ring.seek_by(-1).expect("step back");
        assert_eq!(at, 188, "the keyframe from 10 s ago");
        ring.close();
        let cancel = Arc::new(AtomicBool::new(false));
        let got = read_all(&ring, &cancel);
        assert_eq!(got.len(), 188 * 2);
        assert_eq!(got[187], b'B');
        assert_eq!(got[188 + 187], b'C');
    }

    #[test]
    fn ten_seconds_back_lands_inside_the_previous_file() {
        // Playhead is 7 s into the second file. −10 s is the keyframe 3 s into the
        // first file, not the first byte of that file.
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_key(0, b'A'), t0).unwrap();
        ring.write(&ts_key(3 * 90_000, b'B'), t0 + Duration::from_secs(3))
            .unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(7)).unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(17))
            .unwrap();
        let at = ring.seek_by(-1).expect("step back");
        assert_eq!(at, 188, "three seconds into the previous file");
    }

    #[test]
    fn an_iframe_without_the_random_access_bit_is_a_seek_point() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_fill(), t0).unwrap();
        ring.write(&ts_iframe(8 * 90_000, b'I'), t0 + Duration::from_secs(8))
            .unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(20))
            .unwrap();
        let at = ring.seek_by(-1).expect("step back");
        assert_eq!(at, 188, "the I-picture, not the later timeline byte");
    }

    #[test]
    fn a_second_step_follows_where_playback_moved() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(120)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_key(0, b'A'), t0).unwrap();
        ring.write(&ts_key(10 * 90_000, b'B'), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&ts_key(20 * 90_000, b'C'), t0 + Duration::from_secs(20))
            .unwrap();
        // Far enough past the playhead that catching the 20 s key does not look like live.
        ring.write(&vec![0x47u8; 80_000], t0 + Duration::from_secs(30))
            .unwrap();
        let first = ring.seek_by(-1).expect("first step");
        assert_eq!(first, 188 * 2, "the 20 s keyframe");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut reader = ring.reader(cancel);
        let mut buf = [0u8; 188];
        assert_eq!(reader.read(&mut buf).unwrap(), 188);
        let second = ring.seek_by(-1).expect("second step");
        assert_eq!(
            second,
            188 * 2,
            "measured from where the reader moved, not the first landing"
        );
    }

    #[test]
    fn live_opens_on_the_latest_keyframe() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_key(0, b'A'), t0).unwrap();
        ring.write(&ts_key(10 * 90_000, b'B'), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(12))
            .unwrap();
        assert!(ring.seek_by(-1).is_some());
        let at = ring.jump_live().expect("back to live");
        assert_eq!(at, 188, "the keyframe, not the byte at the live edge");
        assert!(ring.status().at_live);
        assert!(ring.jump_live().is_none());
    }

    #[test]
    fn seek_behind_lands_on_the_preceding_keyframe() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_key(0, b'A'), t0).unwrap();
        ring.write(&ts_key(10 * 90_000, b'B'), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&ts_key(20 * 90_000, b'C'), t0 + Duration::from_secs(20))
            .unwrap();
        ring.write(&vec![0x47u8; 80_000], t0 + Duration::from_secs(30))
            .unwrap();
        // 15 s before the 30 s edge is 15 s, whose preceding keyframe is 10 s.
        let at = ring.seek_behind(Duration::from_secs(15)).expect("rewind");
        assert_eq!(at, 188, "the 10 s keyframe");
        assert!(!ring.status().at_live);
        let live = ring.seek_behind(Duration::ZERO).expect("back to live");
        assert!(live >= 188 * 2);
        assert!(ring.status().at_live || ring.status().behind < Duration::from_secs(4));
    }

    #[test]
    fn a_size_probe_keeps_the_rewind_pin() {
        // avio_size seeks to the end and back. That used to look like the playhead
        // had caught live, so the Live button then did nothing.
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_key(0, b'A'), t0).unwrap();
        ring.write(&ts_key(10 * 90_000, b'B'), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&vec![0x47u8; 80_000], t0 + Duration::from_secs(20))
            .unwrap();
        let at = ring.seek_by(-1).expect("step back");
        assert!(ring.status().pinned);
        assert!(!ring.status().at_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut reader = ring.reader(cancel);
        let end = reader.seek(SeekFrom::End(0)).unwrap();
        reader.seek(SeekFrom::Start(at)).unwrap();
        assert!(end > at);
        assert!(ring.status().pinned, "the size probe dropped the rewind");
        assert!(!ring.status().at_live);
        assert!(ring.jump_live().is_some());
    }

    #[test]
    fn live_skips_a_keyframe_older_than_one_group() {
        let ring = SharedRing::open(
            scratch(),
            RingOpts::testing(Duration::from_secs(10), Duration::from_secs(60)),
        )
        .unwrap();
        let t0 = Instant::now();
        ring.write(&ts_key(0, b'A'), t0).unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(10))
            .unwrap();
        ring.write(&ts_fill(), t0 + Duration::from_secs(20))
            .unwrap();
        assert!(ring.seek_by(-1).is_some());
        let at = ring.jump_live().expect("back to live");
        assert_eq!(at, 188 * 3, "the edge, not a keyframe from 20 s ago");
    }

    #[test]
    fn disk_free_on_the_temp_dir_is_some() {
        let d = std::env::temp_dir();
        assert!(disk_free(&d).is_some());
    }

    /// One 188-byte TS packet: random-access PES with a PTS, marker in the last byte.
    fn ts_key(pts90: i64, marker: u8) -> [u8; 188] {
        let mut p = [0xffu8; 188];
        p[0] = 0x47;
        p[1] = 0x41; // payload-unit start, pid 0x100
        p[2] = 0x00;
        p[3] = 0x30; // adaptation + payload
        p[4] = 1;
        p[5] = 0x40; // random_access_indicator
        let pes = &mut p[6..];
        pes[0] = 0;
        pes[1] = 0;
        pes[2] = 1;
        pes[3] = 0xe0;
        pes[4] = 0;
        pes[5] = 0;
        pes[6] = 0x80;
        pes[7] = 0x80; // PTS only
        pes[8] = 5;
        pes[9] = (((pts90 >> 29) as u8) & 0x0e) | 0x21;
        pes[10] = (pts90 >> 22) as u8;
        pes[11] = (((pts90 >> 14) as u8) & 0xfe) | 1;
        pes[12] = (pts90 >> 7) as u8;
        pes[13] = (((pts90 as u8) << 1) & 0xfe) | 1;
        p[187] = marker;
        p
    }

    /// MPEG-2 I-picture with a PTS and no random-access bit.
    fn ts_iframe(pts90: i64, marker: u8) -> [u8; 188] {
        let mut p = ts_key(pts90, marker);
        p[5] = 0x00;
        let es = &mut p[20..];
        es[0] = 0x00;
        es[1] = 0x00;
        es[2] = 0x01;
        es[3] = 0x00;
        es[4] = 0x00;
        es[5] = 0x08; // picture_coding_type 1
        p
    }

    /// A null packet. Not a keyframe.
    fn ts_fill() -> [u8; 188] {
        let mut p = [0xffu8; 188];
        p[0] = 0x47;
        p[1] = 0x1f;
        p[2] = 0xff;
        p[3] = 0x10;
        p
    }
}
