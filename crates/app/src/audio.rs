//! Sound output: one rodio device stream, fed from the player's [`AudioOut`].
//!
//! Adapted from nvrlink's sink thread. The difference that matters is timing: the
//! source pulls PCM tagged with PTS from `AudioOut`, which publishes the audio clock at
//! each pull, so the picture can follow what is heard. The device latency comes from
//! the sink's real buffer size (rodio picks it; ~50 ms by default), not a guess.

use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use video::AudioOut;

struct Shared {
    /// f32 bits, 0–1 (0 while muted).
    volume: AtomicU32,
    stop: AtomicBool,
}

/// Handle to the sound output; cheap to clone. The device opens on first use.
#[derive(Clone)]
pub struct Audio {
    out: Arc<AudioOut>,
    shared: Arc<Shared>,
    started: Arc<AtomicBool>,
    /// Why there is no sound device, if there isn't one.
    pub error: Arc<Mutex<Option<String>>>,
}

impl Audio {
    pub fn new(out: Arc<AudioOut>) -> Self {
        Self {
            out,
            shared: Arc::new(Shared {
                volume: AtomicU32::new(0.8f32.to_bits()),
                stop: AtomicBool::new(false),
            }),
            started: Arc::default(),
            error: Arc::default(),
        }
    }

    /// Open the device (once) in a background thread.
    pub fn ensure_started(&self) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let (out, shared, error) = (self.out.clone(), self.shared.clone(), self.error.clone());
        let r = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || audio_thread(out, shared, error));
        if let Err(e) = r {
            *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(e.to_string());
        }
    }

    /// Close the device (window closing).
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }

    /// Effective volume (0–1); pass 0 to mute. The audio clock keeps running.
    pub fn set_volume(&self, v: f32) {
        self.shared
            .volume
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
}

/// A never-ending source pulling 10 ms at a time from `AudioOut` (silence while it
/// fills), until `done`.
struct Stream {
    out: Arc<AudioOut>,
    shared: Arc<Shared>,
    done: Arc<AtomicBool>,
    rate: u32,
    chunk: Vec<f32>,
    pos: usize,
}

impl Iterator for Stream {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.done.load(Ordering::Relaxed) {
            return None;
        }
        // The stream's sample rate changed: end at once rather than play the new audio at
        // this rate (pitch-shifted) and move the clock until the audio thread notices.
        // A rate of 0 (between channels) isn't a change.
        let rate = self.out.rate();
        if rate != 0 && rate != self.rate {
            return None;
        }
        if self.pos >= self.chunk.len() {
            let frames = (self.rate as usize / 100).max(1);
            self.chunk.resize(frames * 2, 0.0);
            self.out.pull(&mut self.chunk, Instant::now());
            self.pos = 0;
        }
        let v = f32::from_bits(self.shared.volume.load(Ordering::Relaxed));
        let s = self.chunk[self.pos] * v;
        self.pos += 1;
        Some(s)
    }
}

impl rodio::Source for Stream {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> rodio::ChannelCount {
        NonZero::<u16>::new(2).expect("non-zero")
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        NonZero::new(self.rate).unwrap_or(NonZero::<u32>::MIN)
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// Clock settings for a device buffer of `buffer`: the device callback takes a whole
/// buffer of 10 ms pulls at once and the last one is heard about two buffers later (the
/// one playing, then this one), minus that chunk.
///
/// `period` is how long the picture may freewheel after the last publish. It must be
/// longer than a late device callback: a short period froze the clock then snapped
/// forward (felt like slow-down then catch-up).
pub fn clock_timing(buffer: Duration) -> (Duration, Duration) {
    let latency = (buffer * 2).saturating_sub(Duration::from_millis(10));
    let period = (buffer * 4).max(Duration::from_millis(250));
    (latency, period)
}

fn audio_thread(out: Arc<AudioOut>, shared: Arc<Shared>, error: Arc<Mutex<Option<String>>>) {
    let mut sink = match rodio::DeviceSinkBuilder::open_default_sink() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("no audio output: {e}");
            *error.lock().unwrap_or_else(|p| p.into_inner()) = Some(e.to_string());
            silent_clock(&out, &shared);
            return;
        }
    };
    sink.log_on_drop(false);
    let cfg = *sink.config();
    let device_rate = cfg.sample_rate().get();
    let buffer = match cfg.buffer_size() {
        rodio::cpal::BufferSize::Fixed(n) => {
            Duration::from_secs_f64(f64::from(*n) / f64::from(device_rate.max(1)))
        }
        rodio::cpal::BufferSize::Default => Duration::from_millis(50),
    };
    let (latency, period) = clock_timing(buffer);
    log::info!("audio device: {device_rate} Hz, buffer {buffer:?}, clock latency {latency:?}");
    out.clock.set_latency(latency);
    out.clock.set_period(period);

    // The source follows the stream's sample rate; a new rate gets a new source (rodio's
    // mixer resamples to the device).
    let mut playing: Option<(u32, Arc<AtomicBool>)> = None;
    while !shared.stop.load(Ordering::Relaxed) {
        let rate = out.rate();
        if rate > 0 && playing.as_ref().is_none_or(|(r, _)| *r != rate) {
            if let Some((_, done)) = playing.take() {
                done.store(true, Ordering::Relaxed);
            }
            let done = Arc::new(AtomicBool::new(false));
            sink.mixer().add(Stream {
                out: out.clone(),
                shared: shared.clone(),
                done: done.clone(),
                rate,
                chunk: Vec::new(),
                pos: 0,
            });
            playing = Some((rate, done));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Some((_, done)) = playing {
        done.store(true, Ordering::Relaxed);
    }
}

/// No sound device: take the decoded audio away in real time anyway, silently. Without
/// a reader the audio ring fills up, the disk-backed player waits for room, and the
/// picture freezes; with this the clock runs and the picture plays.
fn silent_clock(out: &AudioOut, shared: &Shared) {
    out.clock.set_latency(Duration::ZERO);
    out.clock.set_period(Duration::from_millis(250));
    let step = Duration::from_millis(10);
    let mut buf = Vec::new();
    let mut due = Instant::now();
    while !shared.stop.load(Ordering::Relaxed) {
        due += step;
        if let Some(w) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(w);
        } else {
            // Fell behind (a suspended machine): don't race to catch up.
            due = Instant::now();
        }
        let rate = match out.rate() {
            0 => 48_000,
            r => r,
        };
        let frames = (rate as usize / 100).max(1);
        buf.resize(frames * 2, 0.0);
        out.pull(&mut buf, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_timing_from_the_buffer() {
        let (lat, per) = clock_timing(Duration::from_millis(50));
        assert_eq!(lat, Duration::from_millis(90));
        assert_eq!(per, Duration::from_millis(250));
        let (lat2, per2) = clock_timing(Duration::from_millis(100));
        assert_eq!(lat2, Duration::from_millis(190));
        assert_eq!(per2, Duration::from_millis(400));
    }

    #[test]
    fn the_source_pulls_and_applies_volume() {
        let out = Arc::new(AudioOut::new());
        out.push(&video::Pcm {
            rate: 48_000,
            channels: 2,
            samples: vec![0.5; 48 * 450 * 2], // above AUDIO_TARGET so the ring starts playing
            pts_us: Some(0),
        });
        let shared = Arc::new(Shared {
            volume: AtomicU32::new(0.5f32.to_bits()),
            stop: AtomicBool::new(false),
        });
        let mut s = Stream {
            out: out.clone(),
            shared,
            done: Arc::default(),
            rate: 48_000,
            chunk: Vec::new(),
            pos: 0,
        };
        assert_eq!(s.next(), Some(0.25));
        // The pull published the clock.
        assert!(out.clock.now(Instant::now()).is_some());
        s.done.store(true, Ordering::Relaxed);
        assert_eq!(s.next(), None);
    }

    #[test]
    fn the_source_ends_itself_when_the_rate_changes() {
        let out = Arc::new(AudioOut::new());
        let pcm = |rate: u32| video::Pcm {
            rate,
            channels: 2,
            samples: vec![0.5; 2 * rate as usize / 2],
            pts_us: Some(0),
        };
        out.push(&pcm(48_000));
        let shared = Arc::new(Shared {
            volume: AtomicU32::new(1.0f32.to_bits()),
            stop: AtomicBool::new(false),
        });
        let mut s = Stream {
            out: out.clone(),
            shared,
            done: Arc::default(),
            rate: 48_000,
            chunk: Vec::new(),
            pos: 0,
        };
        assert!(s.next().is_some());
        // Between channels (rate 0) it keeps going (silence).
        out.reset();
        assert!(s.next().is_some());
        // A 44.1 kHz stream: this 48 kHz source ends.
        out.push(&pcm(44_100));
        assert_eq!(s.next(), None);
    }
}
