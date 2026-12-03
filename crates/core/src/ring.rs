//! On-disk MPEG-TS rewind buffer: one file per tune.
//!
//! The tuner delivers in real time. The whole session is appended to `buffer.ts`.
//! Every [`SEGMENT`] the writer remembers the file offset, which is what Left/Right
//! jumps to. While paused, nothing is forgotten: if the window hits the cap, ingest
//! stops and [`RingStatus::full`] is set rather than overwriting the paused spot.
//! Below 1 GB free, the file also refuses to grow. Bytes already behind the playhead
//! and past the cap are punched out of the file when the OS allows it, so a long
//! viewing session does not keep the whole recording.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How far one Left/Right step moves.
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
    /// How far the reader is behind the newest bookmark, in steps of [`SEGMENT`].
    pub behind: Duration,
    /// Approximate time stored (bookmark count × segment length).
    pub buffered: Duration,
    /// Bookmarks in the window. One file holds all of them.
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
    /// Restarted whenever a byte arrives.
    pub stall: Duration,
}

impl RingOpts {
    /// 10 s steps, 30 minutes, stop growing under 1 GB free.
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

/// Where a new reader begins.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The start of this tune, even if a few bookmarks were written before the reader
    /// was created.
    Oldest,
    /// The bookmark [`Inner::cursor`] names.
    Cursor,
    /// The current end of the file (back to live).
    Tail,
}

struct Mark {
    id: u64,
    offset: u64,
}

struct Inner {
    dir: PathBuf,
    path: PathBuf,
    segment: Duration,
    max_marks: usize,
    min_free: u64,
    free: FreeSpace,
    stall: Duration,
    marks: VecDeque<Mark>,
    file: Option<File>,
    len: u64,
    opened_at: Option<Instant>,
    next_id: u64,
    paused: bool,
    pinned: bool,
    full: bool,
    disk_low: bool,
    origin: Origin,
    /// Bookmark a seek lands on.
    cursor: u64,
    /// Bookmark the current reader is in. Eviction will not pass it.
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
    /// `dir` is created and removed when the last handle drops. The stream itself is
    /// `buffer.ts` inside it.
    pub fn open(dir: impl Into<PathBuf>, opts: RingOpts) -> io::Result<Self> {
        if opts.segment.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "segment length is zero",
            ));
        }
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let max_marks = (opts.cap.as_secs().div_ceil(opts.segment.as_secs())).max(1) as usize;
        let path = dir.join("buffer.ts");
        let inner = Inner {
            dir,
            path,
            segment: opts.segment,
            max_marks,
            min_free: opts.min_free,
            free: opts.free,
            stall: opts.stall,
            marks: VecDeque::new(),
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
        let new_window = g
            .opened_at
            .is_none_or(|t| now.saturating_duration_since(t) >= g.segment);
        if new_window && g.opened_at.is_some() && !g.make_room() {
            g.full = true;
            return Ok(WriteStatus::Full);
        }
        if new_window {
            g.start_window(now)?;
        }
        g.write_all(data)?;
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

    /// Move the restart point by `delta` bookmarks. `true` when the player has to reopen
    /// (the position actually changed).
    pub fn seek_by(&self, delta: i32) -> bool {
        if delta == 0 {
            return false;
        }
        let mut g = self.lock();
        if g.marks.is_empty() {
            return false;
        }
        // Live playback sits at the end of the file, past the current bookmark.
        // The first step back lands on that bookmark (the start of this 10 s), unless
        // the window only just opened — then it would barely move, so step further.
        if g.origin == Origin::Tail && delta < 0 {
            let into = g
                .opened_at
                .map(|t| Instant::now().saturating_duration_since(t))
                .unwrap_or(g.segment);
            if into >= g.segment / 2 {
                let tail = g.marks.back().map(|m| m.id);
                g.reading = Some(g.cursor);
                g.pinned = tail.is_some_and(|t| t != g.cursor);
                g.origin = Origin::Cursor;
                g.reader_gen = g.reader_gen.wrapping_add(1);
                self.owner.cv.notify_all();
                return true;
            }
        }
        let ids: Vec<u64> = g.marks.iter().map(|m| m.id).collect();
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
        g.origin = Origin::Cursor;
        g.reader_gen = g.reader_gen.wrapping_add(1);
        self.owner.cv.notify_all();
        true
    }

    /// Clear pause and pin to the end of the file. `true` when the player has to reopen.
    pub fn jump_live(&self) -> bool {
        let mut g = self.lock();
        let tail = g.marks.back().map(|m| m.id);
        let restart = match tail {
            // Oldest means the viewer has been following the file since the tune.
            // Already on its last bookmark: Live is a no-op, not another restart.
            Some(tail) => g.pinned || g.cursor != tail || g.origin == Origin::Cursor,
            None => false,
        };
        g.paused = false;
        g.pinned = false;
        g.origin = Origin::Tail;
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
        let cur = g
            .reading
            .filter(|id| g.marks.iter().any(|m| m.id == *id))
            .or_else(|| g.marks.iter().any(|m| m.id == g.cursor).then_some(g.cursor));
        let behind_n = match (g.marks.back().map(|m| m.id), cur) {
            (Some(tail), Some(cur)) => {
                let ti = g.marks.iter().position(|m| m.id == tail).unwrap_or(0);
                let ci = g.marks.iter().position(|m| m.id == cur).unwrap_or(ti);
                ti.saturating_sub(ci)
            }
            _ => 0,
        };
        RingStatus {
            paused: g.paused,
            pinned: g.pinned,
            full: g.full,
            disk_low: g.disk_low,
            at_live: !g.paused && behind_n == 0,
            behind: g.segment * behind_n as u32,
            buffered: g.segment * g.marks.len() as u32,
            segments: g.marks.len(),
        }
    }

    /// A reader. Created while the file is still empty, it starts at the first byte
    /// written. After a seek it starts at that bookmark; after Live, at the end.
    pub fn reader(&self, cancel: Arc<AtomicBool>) -> RingReader {
        let g = self.lock();
        RingReader {
            owner: Arc::clone(&self.owner),
            cancel,
            epoch: g.reader_gen,
            stall: g.stall,
            origin: g.origin,
            path: g.path.clone(),
            offset: 0,
            positioned: false,
            file: None,
            idle: None,
        }
    }

    pub fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        // Dropping the file hands the bytes to the kernel. The reader has its own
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
    fn make_room(&mut self) -> bool {
        while self.marks.len() >= self.max_marks {
            if !self.evict_oldest() {
                return false;
            }
        }
        true
    }

    fn evict_oldest(&mut self) -> bool {
        // Keep the open tail, and while paused keep the whole window (don't overwrite
        // the spot the user is sitting on). A seek pins everything from the cursor on.
        if self.marks.len() <= 1 || self.paused {
            return false;
        }
        let id = self.marks[0].id;
        if self.reading == Some(id) {
            return false;
        }
        if self.pinned {
            let keep = self.reading.unwrap_or(self.cursor);
            if id >= keep {
                return false;
            }
        }
        self.marks.pop_front();
        if let (Some(file), Some(retain)) =
            (self.file.as_ref(), self.marks.front().map(|m| m.offset))
        {
            release_prefix(file, retain);
        }
        true
    }

    fn start_window(&mut self, now: Instant) -> io::Result<()> {
        if self.file.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.file = Some(file);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.marks.push_back(Mark {
            id,
            offset: self.len,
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
        Ok(())
    }
}

enum Open {
    Ready,
    Wait,
    Eof,
}

/// `Read` over the one buffer file, from a start offset forward, blocking at the live edge.
pub struct RingReader {
    owner: Arc<Owner>,
    cancel: Arc<AtomicBool>,
    epoch: u64,
    stall: Duration,
    origin: Origin,
    path: PathBuf,
    offset: u64,
    positioned: bool,
    file: Option<File>,
    idle: Option<Instant>,
}

impl RingReader {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.owner.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `true` when this reader should return end-of-stream. A seek bumps the generation
    /// before the old player is cancelled; wait for that cancel so the end is not
    /// reported as "the broadcast ended" (which would retune).
    fn finish(&self) -> bool {
        let replaced = self.lock().reader_gen != self.epoch;
        if self.cancel.load(Ordering::Relaxed) {
            return true;
        }
        if !replaced {
            return false;
        }
        while !self.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    fn wait(&self) {
        let g = self.lock();
        let _ = self
            .owner
            .cv
            .wait_timeout(g, Duration::from_millis(200))
            .unwrap_or_else(|e| e.into_inner());
    }

    fn start_offset(origin: Origin, cursor: u64, len: u64, marks: &VecDeque<Mark>) -> u64 {
        match origin {
            Origin::Oldest => marks.front().map(|m| m.offset).unwrap_or(0),
            Origin::Tail => len,
            Origin::Cursor => marks
                .iter()
                .find(|m| m.id == cursor)
                .map(|m| m.offset)
                .unwrap_or(len),
        }
    }

    fn open_at(&mut self) -> io::Result<Open> {
        let offset = if self.positioned {
            let keep = self.lock().marks.front().map(|m| m.offset).unwrap_or(0);
            self.offset.max(keep)
        } else {
            let g = self.lock();
            if g.marks.is_empty() {
                return Ok(if g.closed { Open::Eof } else { Open::Wait });
            }
            Self::start_offset(self.origin, g.cursor, g.len, &g.marks)
        };
        self.offset = offset;
        self.positioned = true;
        {
            let mut g = self.lock();
            if g.reader_gen == self.epoch {
                g.reading = g
                    .marks
                    .iter()
                    .rev()
                    .find(|m| m.offset <= offset)
                    .map(|m| m.id);
            }
        }
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(offset))?;
        self.file = Some(file);
        self.idle = None;
        Ok(Open::Ready)
    }

    fn note_reading(&mut self) {
        let mut g = self.lock();
        if g.reader_gen != self.epoch {
            return;
        }
        g.reading = g
            .marks
            .iter()
            .rev()
            .find(|m| m.offset <= self.offset)
            .map(|m| m.id);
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
            if self.file.is_none() {
                match self.open_at()? {
                    Open::Ready => continue,
                    Open::Wait => {
                        self.wait();
                        continue;
                    }
                    Open::Eof => return Ok(0),
                }
            }
            let n = match self.file.as_mut().expect("open").read(buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n > 0 {
                self.offset += n as u64;
                self.idle = None;
                self.note_reading();
                return Ok(n);
            }
            // Caught up with the writer, or this handle can't see the append yet.
            let (len, closed, held) = {
                let g = self.lock();
                (g.len, g.closed, g.full || g.disk_low)
            };
            if self.offset < len {
                // Windows does not always surface an append on the same handle.
                self.file = None;
                continue;
            }
            if closed {
                return Ok(0);
            }
            if held {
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
            self.wait();
            // Same handle on Unix: the next read sees bytes appended after the last EOF.
            #[cfg(windows)]
            {
                self.file = None;
            }
        }
    }
}

/// Forget `retain_from` bytes at the front of `file`. Failure leaves them in place;
/// the reader still starts at the retained bookmark, so the only cost is disk.
fn release_prefix(file: &File, retain_from: u64) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let align = 4096u64;
        let len = retain_from - (retain_from % align);
        if len == 0 {
            return;
        }
        let _ = unsafe {
            libc::fallocate(
                file.as_raw_fd(),
                libc::FALLOC_FL_KEEP_SIZE | libc::FALLOC_FL_PUNCH_HOLE,
                0,
                len as libc::off_t,
            )
        };
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        #[repr(C)]
        struct Punch {
            flags: u32,
            reserved: u32,
            offset: i64,
            length: i64,
        }
        let align = 4096u64;
        let len = retain_from - (retain_from % align);
        if len == 0 {
            return;
        }
        let hole = Punch {
            flags: 0,
            reserved: 0,
            offset: 0,
            length: len as i64,
        };
        // F_PUNCHHOLE
        unsafe {
            libc::fcntl(file.as_raw_fd(), 99, &hole);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let align = 65_536u64;
        let len = retain_from - (retain_from % align);
        if len == 0 {
            return;
        }
        unsafe {
            let mut returned = 0u32;
            let handle = file.as_raw_handle();
            windows_ioctl(
                handle,
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
            );
            let range = [0i64, len as i64];
            windows_ioctl(
                handle,
                FSCTL_SET_ZERO_DATA,
                range.as_ptr().cast(),
                std::mem::size_of_val(&range) as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
            );
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (file, retain_from);
    }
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
const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
#[cfg(windows)]
const FSCTL_SET_ZERO_DATA: u32 = 0x0009_80C8;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        dir: *const u16,
        free_to_caller: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
    fn DeviceIoControl(
        handle: *mut core::ffi::c_void,
        code: u32,
        in_buf: *const core::ffi::c_void,
        in_len: u32,
        out_buf: *mut core::ffi::c_void,
        out_len: u32,
        returned: *mut u32,
        overlapped: *mut core::ffi::c_void,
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

#[cfg(windows)]
unsafe fn windows_ioctl(
    handle: *mut core::ffi::c_void,
    code: u32,
    input: *const core::ffi::c_void,
    input_len: u32,
    output: *mut core::ffi::c_void,
    output_len: u32,
    returned: *mut u32,
) -> i32 {
    unsafe {
        DeviceIoControl(
            handle,
            code,
            input,
            input_len,
            output,
            output_len,
            returned,
            core::ptr::null_mut(),
        )
    }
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
    fn every_window_is_the_same_file() {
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
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["buffer.ts"]);
        assert_eq!(ring.status().segments, 3);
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
        // Room again: the next window may drop the oldest bookmark, but the bytes we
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
