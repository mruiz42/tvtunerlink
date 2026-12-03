//! On-disk MPEG-TS rewind buffer.
//!
//! The tuner delivers in real time, so segments are cut on a wall clock (10 s), not on
//! PTS — this crate has no FFmpeg. The writer appends; a reader starts at the live edge
//! (or at a seek) and follows forward. While paused, the window is not trimmed: if it
//! hits the cap, ingest stops and [`RingStatus::full`] is set rather than overwriting
//! the paused spot. Below 1 GB free, the ring also refuses to grow.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Default segment length. One Left/Right step.
pub const SEGMENT: Duration = Duration::from_secs(10);
/// Default rewind cap.
pub const CAP: Duration = Duration::from_secs(30 * 60);
/// Don't grow the buffer if the disk would drop under this.
pub const MIN_FREE: u64 = 1024 * 1024 * 1024;
/// Reader gives up when the live edge is silent this long (and ingest wasn't stopped
/// on purpose). Longer than the socket stall, so a slow disk doesn't look like a dead tuner.
const READ_STALL: Duration = Duration::from_secs(8);

/// What [`SharedRing::write`] did with the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStatus {
    /// Appended. The reader can see them.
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
    /// How far the reader is behind the newest segment.
    pub behind: Duration,
    /// Approximate time stored (segment count × segment length).
    pub buffered: Duration,
    pub segments: usize,
}

/// Free bytes available for the ring, or `None` when it can't be asked.
pub type FreeSpace = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// How to cut and cap the ring. Tests pass a fake free-space answer.
pub struct RingOpts {
    pub segment: Duration,
    pub cap: Duration,
    pub min_free: u64,
    pub free: FreeSpace,
    /// How long the live edge may sit still before the reader reports the tuner gone.
    /// Restarted whenever a byte arrives. Not "this long after the first catch-up".
    pub stall: Duration,
}

impl RingOpts {
    /// 10 s segments, 30 minutes, stop growing under 1 GB free.
    pub fn standard() -> Self {
        Self {
            segment: SEGMENT,
            cap: CAP,
            min_free: MIN_FREE,
            free: Arc::new(disk_free),
            stall: READ_STALL,
        }
    }

    /// No disk floor, so a unit test doesn't depend on the machine.
    pub fn testing(segment: Duration, cap: Duration) -> Self {
        Self {
            segment,
            cap,
            min_free: 0,
            free: Arc::new(|_| Some(u64::MAX)),
            stall: READ_STALL,
        }
    }
}

struct Seg {
    id: u64,
    path: PathBuf,
}

struct Inner {
    dir: PathBuf,
    segment: Duration,
    max_segs: usize,
    min_free: u64,
    free: FreeSpace,
    stall: Duration,
    segs: VecDeque<Seg>,
    cur: Option<File>,
    cur_opened: Option<Instant>,
    next_id: u64,
    paused: bool,
    pinned: bool,
    full: bool,
    disk_low: bool,
    /// Segment a new reader starts at. 0: nothing written yet.
    cursor: u64,
    /// Segment the current reader is in.
    reading: Option<u64>,
    /// Bumped on seek / jump-to-live so the previous reader stops.
    reader_gen: u64,
    closed: bool,
}

struct Owner {
    inner: Mutex<Inner>,
    cv: Condvar,
    /// Mirrored out of the mutex so the player can poll it without taking the lock.
    paused_flag: Arc<AtomicBool>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        // Last handle: the session directory is only ours.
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
    /// `dir` is created and removed when the last handle drops.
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
            max_segs,
            min_free: opts.min_free,
            free: opts.free,
            stall: opts.stall,
            segs: VecDeque::new(),
            cur: None,
            cur_opened: None,
            next_id: 1,
            paused: false,
            pinned: false,
            full: false,
            disk_low: false,
            cursor: 0,
            reading: None,
            reader_gen: 1,
            closed: false,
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
        if g.min_free > 0 && g.free.as_ref()(&g.dir).is_some_and(|n| n < g.min_free) {
            g.disk_low = true;
            g.full = true;
            return Ok(WriteStatus::Full);
        }
        if g.needs_rotate(now) && !g.make_room() {
            g.full = true;
            return Ok(WriteStatus::Full);
        }
        if g.cur.is_none() || g.needs_rotate(now) {
            g.start_segment(now)?;
        }
        g.cur
            .as_mut()
            .ok_or_else(|| io::Error::other("no segment"))?
            .write_all(data)?;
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

    /// Move the restart point by `delta` segments. `true` when the player has to reopen
    /// (the position actually changed).
    pub fn seek_by(&self, delta: i32) -> bool {
        if delta == 0 {
            return false;
        }
        let mut g = self.lock();
        if g.segs.is_empty() {
            return false;
        }
        let ids: Vec<u64> = g.segs.iter().map(|s| s.id).collect();
        let cur = ids
            .iter()
            .position(|id| *id == g.cursor)
            .unwrap_or(ids.len() - 1);
        let next = (cur as i32 + delta).clamp(0, ids.len() as i32 - 1) as usize;
        let new_id = ids[next];
        if new_id == g.cursor {
            return false;
        }
        let tail = *ids.last().expect("nonempty");
        g.cursor = new_id;
        g.reading = Some(new_id);
        g.pinned = new_id != tail;
        g.reader_gen = g.reader_gen.wrapping_add(1);
        self.owner.cv.notify_all();
        true
    }

    /// Clear pause and pin to the newest segment. `true` when the player has to reopen.
    pub fn jump_live(&self) -> bool {
        let mut g = self.lock();
        let tail = g.segs.back().map(|s| s.id);
        let restart = match tail {
            Some(tail) => g.pinned || g.cursor != tail,
            None => false,
        };
        g.paused = false;
        g.pinned = false;
        self.owner.paused_flag.store(false, Ordering::SeqCst);
        if let Some(tail) = tail {
            g.cursor = tail;
            g.reading = Some(tail);
        }
        if restart {
            g.reader_gen = g.reader_gen.wrapping_add(1);
        }
        self.owner.cv.notify_all();
        restart
    }

    pub fn status(&self) -> RingStatus {
        let g = self.lock();
        let tail = g.segs.back().map(|s| s.id);
        let reading = g.reading.unwrap_or(g.cursor);
        let behind_n = tail.map(|t| t.saturating_sub(reading)).unwrap_or(0);
        RingStatus {
            paused: g.paused,
            pinned: g.pinned,
            full: g.full,
            disk_low: g.disk_low,
            at_live: !g.paused && !g.pinned && behind_n == 0,
            behind: g.segment * behind_n as u32,
            buffered: g.segment * g.segs.len() as u32,
            segments: g.segs.len(),
        }
    }

    /// A reader. If the ring is still empty, it locks onto the oldest segment that
    /// appears (the start of this tune) and follows. A reader made after a seek starts
    /// at the cursor.
    pub fn reader(&self, cancel: Arc<AtomicBool>) -> RingReader {
        let g = self.lock();
        RingReader {
            owner: Arc::clone(&self.owner),
            cancel,
            epoch: g.reader_gen,
            stall: g.stall,
            from_oldest: g.segs.is_empty(),
            current: None,
            file: None,
            idle: None,
        }
    }

    pub fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        if let Some(f) = g.cur.take() {
            let _ = f.sync_all();
        }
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
    fn needs_rotate(&self, now: Instant) -> bool {
        self.cur_opened
            .is_some_and(|t| now.saturating_duration_since(t) >= self.segment)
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
        // Keep the open tail, and while paused keep the whole window (don't overwrite
        // the spot the user is sitting on). A seek pins everything from the cursor on.
        if self.segs.len() <= 1 || self.paused {
            return false;
        }
        let id = self.segs[0].id;
        if self.reading == Some(id) {
            return false;
        }
        if self.pinned {
            let keep = self.reading.unwrap_or(self.cursor);
            if id >= keep {
                return false;
            }
        }
        let seg = self.segs.pop_front().expect("len > 1");
        let _ = fs::remove_file(&seg.path);
        true
    }

    fn start_segment(&mut self, now: Instant) -> io::Result<()> {
        // Drop the previous file. write() already handed those bytes to the kernel, so
        // a reader following the tail can see them without an fsync on this lock.
        self.cur.take();
        let id = self.next_id;
        self.next_id += 1;
        let path = self.dir.join(format!("{id:06}.ts"));
        let file = File::create(&path)?;
        self.segs.push_back(Seg { id, path });
        self.cur = Some(file);
        self.cur_opened = Some(now);
        if !self.pinned {
            self.cursor = id;
        }
        Ok(())
    }
}

/// `Read` over the ring, from a start segment forward, blocking at the live edge.
pub struct RingReader {
    owner: Arc<Owner>,
    cancel: Arc<AtomicBool>,
    epoch: u64,
    stall: Duration,
    from_oldest: bool,
    current: Option<u64>,
    file: Option<File>,
    idle: Option<Instant>,
}

impl RingReader {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.owner.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn superseded(&self, g: &Inner) -> bool {
        g.reader_gen != self.epoch || self.cancel.load(Ordering::Relaxed)
    }
}

/// Which segment to open next. `None` when there isn't one yet (or no later one).
fn pick_id(
    from_oldest: bool,
    current: Option<u64>,
    cursor: u64,
    segs: &VecDeque<Seg>,
) -> Option<u64> {
    if segs.is_empty() {
        return None;
    }
    if let Some(cur) = current {
        return segs.iter().find(|s| s.id > cur).map(|s| s.id);
    }
    if from_oldest {
        return Some(segs[0].id);
    }
    if cursor != 0 && segs.iter().any(|s| s.id == cursor) {
        return Some(cursor);
    }
    segs.iter()
        .find(|s| s.id >= cursor)
        .map(|s| s.id)
        .or_else(|| segs.front().map(|s| s.id))
}

impl Read for RingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(0);
            }
            if self.file.is_none() {
                let opened = {
                    let g = self.lock();
                    if self.superseded(&g) {
                        return Ok(0);
                    }
                    let id = pick_id(self.from_oldest, self.current, g.cursor, &g.segs);
                    let path = id
                        .and_then(|id| g.segs.iter().find(|s| s.id == id).map(|s| s.path.clone()));
                    let closed = g.closed;
                    (id, path, closed)
                };
                if let (Some(id), Some(path)) = (opened.0, opened.1) {
                    let file = File::open(&path)?;
                    let mut g = self.lock();
                    if self.superseded(&g) {
                        return Ok(0);
                    }
                    if g.reader_gen == self.epoch {
                        g.reading = Some(id);
                    }
                    drop(g);
                    self.current = Some(id);
                    self.file = Some(file);
                    self.idle = None;
                    self.from_oldest = false;
                    continue;
                }
                if opened.2 {
                    return Ok(0);
                }
                let g = self.lock();
                let (_g, _) = self
                    .owner
                    .cv
                    .wait_timeout(g, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }

            match self.file.as_mut().expect("file").read(buf) {
                Ok(0) => {}
                Ok(n) => {
                    // Bytes arrived. The stall timer is "silence so far", not
                    // "time since we first caught the live edge".
                    self.idle = None;
                    return Ok(n);
                }
                Err(e) => return Err(e),
            }
            // End of this file. A later segment, a closed ring, or the tail still growing.
            let pos = self
                .file
                .as_mut()
                .expect("file")
                .stream_position()
                .unwrap_or(0);
            let cur = self.current.unwrap_or(0);
            let edge = {
                let g = self.lock();
                if self.superseded(&g) {
                    return Ok(0);
                }
                Edge {
                    later: g.segs.iter().any(|s| s.id > cur),
                    closed: g.closed,
                    held: g.full || g.disk_low,
                }
            };
            if edge.later {
                self.file = None;
                self.idle = None;
                continue;
            }
            if edge.closed {
                return Ok(0);
            }
            if edge.held {
                // Ingest stopped on purpose; the tuner isn't gone.
                self.idle = None;
            } else {
                let started = *self.idle.get_or_insert_with(Instant::now);
                if started.elapsed() >= self.stall {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "no data from the tuner",
                    ));
                }
            }
            {
                let g = self.lock();
                let (_g, _) = self
                    .owner
                    .cv
                    .wait_timeout(g, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner());
            }
            // Re-open so an append is visible (Windows doesn't always surface it on the
            // same handle). The byte offset is the same.
            self.file = None;
            if let Some(id) = self.current {
                let path = {
                    let g = self.lock();
                    g.segs.iter().find(|s| s.id == id).map(|s| s.path.clone())
                };
                if let Some(path) = path {
                    let mut f = File::open(path)?;
                    f.seek(SeekFrom::Start(pos))?;
                    self.file = Some(f);
                } else {
                    self.current = None;
                }
            }
        }
    }
}

struct Edge {
    later: bool,
    closed: bool,
    held: bool,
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
    fn the_cap_drops_segments_already_behind_live() {
        let ring = SharedRing::open(
            scratch(),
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
        // Room again: the next rotation may evict, but the bytes we refused are absent.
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
        assert!(ring.seek_by(-1));
        assert!(ring.status().pinned);
        assert_eq!(ring.status().behind, Duration::from_secs(10));
        assert!(!ring.seek_by(0));
        assert!(ring.jump_live());
        assert!(ring.status().at_live);
        assert!(!ring.jump_live());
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
    fn disk_free_on_the_temp_dir_is_some() {
        let d = std::env::temp_dir();
        assert!(disk_free(&d).is_some());
    }
}
