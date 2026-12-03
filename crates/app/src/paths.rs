//! Where recordings, the guide cache and the rewind buffer live.
//!
//! Logs stay in [`crate::logfile::dir`]. This is the data next to them: Application
//! Support on macOS, `%LOCALAPPDATA%\tvtunerlink` on Windows, the XDG state dir elsewhere.
//! `TVTUNERLINK_STATE` overrides it (tests, and a portable copy).

use std::path::PathBuf;

pub fn data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("TVTUNERLINK_STATE").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(target_os = "macos") {
        env("HOME")
            .map(|h| h.join("Library/Application Support/tvtunerlink"))
            .unwrap_or_else(fallback)
    } else if cfg!(windows) {
        env("LOCALAPPDATA")
            .map(|d| d.join("tvtunerlink"))
            .unwrap_or_else(fallback)
    } else {
        env("XDG_STATE_HOME")
            .or_else(|| env("HOME").map(|h| h.join(".local/state")))
            .map(|d| d.join("tvtunerlink"))
            .unwrap_or_else(fallback)
    }
}

fn fallback() -> PathBuf {
    std::env::temp_dir().join("tvtunerlink")
}

/// Leftover segment files from a crash. Nothing is playing at launch, so the whole
/// rewind directory can go.
pub fn clear_stale_timeshift() {
    let dir = data_dir().join("timeshift");
    if dir.is_dir() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
