//! A log file next to the terminal output, and panics written into it.
//!
//! Started from the Dock, Finder or a shortcut there is no terminal, so without this a
//! panic leaves no trace. Each launch starts a fresh `tvtunerlink.log` and keeps the last one
//! as `tvtunerlink.prev.log` (the one that crashed, once the app has been opened again).

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Where logs go: `~/Library/Logs/tvtunerlink` (macOS), `%LOCALAPPDATA%\tvtunerlink\logs`
/// (Windows), `$XDG_STATE_HOME/tvtunerlink` or `~/.local/state/tvtunerlink` (elsewhere).
pub fn dir() -> Option<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Logs/tvtunerlink"))
    } else if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("tvtunerlink").join("logs"))
    } else {
        env("XDG_STATE_HOME")
            .or_else(|| env("HOME").map(|h| h.join(".local/state")))
            .map(|d| d.join("tvtunerlink"))
    }
}

/// Copies everything to stderr and, if it opened, the log file.
struct Tee(Option<Arc<Mutex<File>>>);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write_all(buf);
        if let Some(f) = &self.0
            && let Ok(mut f) = f.lock()
        {
            let _ = f.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = &self.0
            && let Ok(mut f) = f.lock()
        {
            let _ = f.flush();
        }
        io::stderr().flush()
    }
}

fn open() -> Option<(PathBuf, File)> {
    let dir = dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("tvtunerlink.log");
    let _ = std::fs::rename(&path, dir.join("tvtunerlink.prev.log"));
    let file = File::create(&path).ok()?;
    Some((path, file))
}

/// Set up logging (`RUST_LOG` still wins) and the panic hook. Call once, first thing.
pub fn init() {
    let opened = open();
    let file = opened
        .as_ref()
        .and_then(|(_, f)| f.try_clone().ok())
        .map(|f| Arc::new(Mutex::new(f)));
    env_logger::Builder::from_env(
        env_logger::Env::default()
            .default_filter_or("warn,tvtunerlink=info,video=info,tvtunerlink_core=info"),
    )
    .target(env_logger::Target::Pipe(Box::new(Tee(file.clone()))))
    .init();
    if let Some((path, _)) = &opened {
        log::info!(
            "tvtunerlink {} log: {}",
            env!("CARGO_PKG_VERSION"),
            path.display()
        );
    }

    // The default hook prints to stderr only. Add the thread, the place and a backtrace
    // to the file (always captured: a crash is rare and the trace is the whole point).
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(f) = &file {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("unnamed");
            let bt = std::backtrace::Backtrace::force_capture();
            if let Ok(mut f) = f.lock() {
                let _ = writeln!(f, "PANIC in thread '{name}': {info}\n{bt}");
                let _ = f.flush();
            }
        }
        default(info);
    }));
}
