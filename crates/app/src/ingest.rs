//! Tuner bytes onto the rewind ring, and optionally a recording file.
//!
//! The player reads the ring. This thread is the only one that reads the socket, so a
//! pause (the player stops pulling) does not stall the tuner — until the ring says it
//! is full, and then we stop reading on purpose.
//!
//! Changing channel while a recording is attached switches the thread to file-only: the
//! ring closes, the tuner stays open, and the bytes keep going to the file.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use device::{CancelToken, SharedRing, TunerStream, WriteStatus};

/// The recording file the ingest thread is copying into, if this channel is being recorded.
pub struct TeeFile {
    pub until: i64,
    pub file: std::fs::File,
}

struct Ctrl {
    stop_all: AtomicBool,
    /// Channel change: drop the ring, keep the socket, exit once the file is done.
    file_only: AtomicBool,
}

/// One open tuner socket feeding a ring.
pub struct Ingest {
    pub ring: SharedRing,
    pub tee: Arc<Mutex<Option<TeeFile>>>,
    ctrl: Arc<Ctrl>,
    token: CancelToken,
    thread: Option<JoinHandle<()>>,
}

impl Ingest {
    pub fn start(stream: TunerStream, ring: SharedRing, token: CancelToken) -> Self {
        let tee = Arc::new(Mutex::new(None));
        let ctrl = Arc::new(Ctrl {
            stop_all: AtomicBool::new(false),
            file_only: AtomicBool::new(false),
        });
        let tee2 = Arc::clone(&tee);
        let ctrl2 = Arc::clone(&ctrl);
        let ring2 = ring.clone();
        let thread = std::thread::Builder::new()
            .name("tv-ingest".into())
            .spawn(move || run(stream, ring2, tee2, ctrl2))
            .expect("spawn ingest");
        Self {
            ring,
            tee,
            ctrl,
            token,
            thread: Some(thread),
        }
    }

    pub fn tee_active(&self) -> bool {
        self.tee.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Keep recording after the viewer leaves this channel. Call after the player is
    /// stopped, so its reader doesn't treat the closed ring as "the stream ended".
    pub fn file_only(&self) {
        self.ctrl.file_only.store(true, Ordering::SeqCst);
        self.ring.close();
    }

    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Ingest {
    fn drop(&mut self) {
        self.ctrl.stop_all.store(true, Ordering::SeqCst);
        self.token.cancel();
        self.ring.close();
        if let Some(t) = self.thread.take() {
            // The window must not wait on the socket.
            let _ = std::thread::Builder::new()
                .name("tv-ingest-join".into())
                .spawn(move || {
                    let _ = t.join();
                });
        }
    }
}

fn run(
    mut stream: TunerStream,
    ring: SharedRing,
    tee: Arc<Mutex<Option<TeeFile>>>,
    ctrl: Arc<Ctrl>,
) {
    let mut held: Option<Vec<u8>> = None;
    let mut buf = [0u8; 65_536];
    loop {
        if ctrl.stop_all.load(Ordering::Relaxed) {
            break;
        }
        let file_only = ctrl.file_only.load(Ordering::Relaxed);
        if file_only && !tee_live(&tee) {
            break;
        }
        let chunk = if let Some(c) = held.take() {
            c
        } else {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => buf[..n].to_vec(),
                Err(_) => break,
            }
        };
        if !file_only && !ring.is_closed() {
            match ring.write(&chunk, Instant::now()) {
                Ok(WriteStatus::Stored) => {}
                Ok(WriteStatus::Full) => {
                    // Cap while paused, or the disk floor. Hold the bytes and try again;
                    // the tuner isn't read until there's room (or we switch to file-only).
                    held = Some(chunk);
                    ring.wait(Duration::from_millis(200));
                    continue;
                }
                Err(_) if ctrl.file_only.load(Ordering::Relaxed) => {}
                Err(_) => break,
            }
        }
        let still = write_tee(&tee, &chunk);
        if file_only && !still {
            break;
        }
    }
}

fn tee_live(tee: &Mutex<Option<TeeFile>>) -> bool {
    tee.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// `true` while a file is still being written.
fn write_tee(tee: &Mutex<Option<TeeFile>>, chunk: &[u8]) -> bool {
    let mut g = tee.lock().unwrap_or_else(|e| e.into_inner());
    let Some(t) = g.as_mut() else {
        return false;
    };
    if unix_now() >= t.until || t.file.write_all(chunk).is_err() {
        if let Some(t) = g.take() {
            let _ = t.file.sync_all();
        }
        return false;
    }
    true
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
