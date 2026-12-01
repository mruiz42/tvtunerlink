//! One-shot background requests for the GUI: run a blocking call on a thread, wake the
//! window when it's done, and poll the result from `update`. No async runtime needed.

use std::sync::mpsc::{Receiver, channel};

use eframe::egui;

/// A running (or finished) background call.
pub struct Job<T>(Receiver<T>);

impl<T: Send + 'static> Job<T> {
    pub fn spawn(ctx: &egui::Context, f: impl FnOnce() -> T + Send + 'static) -> Self {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("job".into())
            .spawn(move || {
                let _ = tx.send(f());
                ctx.request_repaint();
            })
            .expect("spawn a job thread");
        Self(rx)
    }

    /// The result once it's there (`Some` exactly once). A job whose thread died counts
    /// as never finishing; callers keep their own timeouts where it matters.
    pub fn poll(&self) -> Option<T> {
        self.0.try_recv().ok()
    }
}
