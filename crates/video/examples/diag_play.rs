//! Headless live playback diagnostics (READ-ONLY: one GET of a stream URL).
//!
//!     cargo run --release -p video --example diag_play -- "http://<tuner>:5004/auto/v7.1?duration=15"
//!
//! Plays the stream through the real pipeline with a simulated sound card (no output
//! device) and prints: time to the tuner's answer, to the first picture and to sound,
//! the codec and hardware backend, audio tracks, frame rates in and out, frames dropped
//! by the picker, decode resets and the A/V offset at the end. Add `?duration=` so the
//! tuner frees itself even if this is killed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tvtunerlink_core::{CancelToken, StreamOpts, TunerStream};
use video::{AudioOut, Player, PlayerEvent, PlayerOpts, Presenter};

fn main() {
    let Some(url) = std::env::args().nth(1) else {
        eprintln!("usage: diag_play <stream-url?duration=N>");
        std::process::exit(2);
    };
    let secs: u64 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let t0 = Instant::now();
    let token = CancelToken::new();
    let stream = match TunerStream::open(&url, &StreamOpts::default(), &token) {
        Ok(s) => s,
        Err(e) => {
            println!("tune failed after {:?}: {e} ({})", t0.elapsed(), e.kind());
            std::process::exit(1);
        }
    };
    let answered = t0.elapsed();
    let audio = Arc::new(AudioOut::new());
    let player = Player::start(stream, audio.clone(), PlayerOpts::default());

    // Simulated sound card: 10 ms every 10 ms; note when sound first plays.
    let stop = Arc::new(AtomicBool::new(false));
    let first_sound = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let sink = {
        let (audio, stop, first) = (audio.clone(), stop.clone(), first_sound.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0.0f32; 960];
            let start = Instant::now();
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                if let Some(w) =
                    (start + Duration::from_millis(10) * n).checked_duration_since(Instant::now())
                {
                    std::thread::sleep(w);
                }
                audio.pull(&mut buf, Instant::now());
                if audio.playing() {
                    first.lock().unwrap().get_or_insert_with(Instant::now);
                }
            }
        })
    };

    let mut p = Presenter::new();
    let (mut decoded, mut first_frame, mut first_pts, mut last_pts) = (0u64, None, None, None);
    let end = Instant::now() + Duration::from_secs(secs);
    let mut stopped = None;
    let (mut levels, mut next_report) = (Vec::new(), Instant::now() + Duration::from_secs(1));
    while Instant::now() < end && stopped.is_none() {
        let now = Instant::now();
        while !p.picker.is_full() {
            match player.frames.try_recv() {
                Ok(f) => {
                    decoded += 1;
                    first_pts.get_or_insert(f.pts_us.unwrap_or(0));
                    last_pts = f.pts_us;
                    p.push(f, now);
                }
                Err(_) => break,
            }
        }
        while let Ok(e) = player.events.try_recv() {
            match e {
                PlayerEvent::Opened {
                    codec,
                    tracks,
                    track,
                } => {
                    println!("opened after {:?}: {} ", t0.elapsed(), codec.name());
                    for (i, t) in tracks.iter().enumerate() {
                        println!(
                            "  audio {i}{}: {} {}ch {}{}",
                            if Some(i) == track { "*" } else { "" },
                            t.codec,
                            t.channels,
                            t.language.as_deref().unwrap_or("-"),
                            if t.visual_impaired {
                                " (described video)"
                            } else {
                                ""
                            }
                        );
                    }
                }
                PlayerEvent::Decoder { hw } => {
                    println!("  video decoder: {}", hw.unwrap_or("software"))
                }
                PlayerEvent::FirstFrame { at } => first_frame = Some(at - t0),
                PlayerEvent::Stopped(r) => stopped = Some(r),
                _ => {}
            }
        }
        p.tick(&audio, now, 8_000);
        if now >= next_report {
            levels.push(format!("{:.0}", audio.level().as_secs_f64() * 1000.0));
            next_report += Duration::from_secs(1);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let wall = t0.elapsed();
    let offset = match (p.clock(), audio.clock.now(Instant::now())) {
        (Some(v), Some(a)) => format!("{:+.1} ms", (v - a) as f64 / 1000.0),
        _ => "n/a".into(),
    };
    let span = match (first_pts, last_pts) {
        (Some(a), Some(b)) if b > a => (b - a) as f64 / 1e6,
        _ => 0.0,
    };
    println!("tuner answered after {answered:?}");
    println!("first picture after {first_frame:?}");
    println!(
        "sound after {:?}",
        first_sound.lock().unwrap().map(|t| t - t0)
    );
    println!(
        "frames: {decoded} decoded ({:.2} fps of stream time), {} presented, {} dropped late, {} resets, clock {:?}",
        if span > 0.0 {
            decoded as f64 / span
        } else {
            0.0
        },
        p.picker.presented,
        p.picker.dropped,
        p.resets,
        p.mode()
    );
    let (d, r) = audio.drift_stats();
    println!("audio level each second (ms): {}", levels.join(" "));
    println!(
        "audio level {:?}, drift fixes −{d}/+{r}, A/V offset {offset}",
        audio.level()
    );
    println!("stopped: {:?} after {wall:?}", stopped);
    token.cancel();
    player.stop();
    stop.store(true, Ordering::Relaxed);
    let _ = sink.join();
}
