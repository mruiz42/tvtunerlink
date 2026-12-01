//! Shared helpers for the clip-based tests.
#![allow(dead_code)]

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use video::{AudioDecoder, Demuxer, Frame, HwMode, PacketKind, Pcm, VideoPipeline};

/// The generated clip, or `None` (test skipped visibly) when it hasn't been generated.
/// With `TVTUNERLINK_REQUIRE_CLIPS=1` a missing clip fails the test instead.
pub fn clip(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/clips")
        .join(name);
    if p.is_file() {
        return Some(p);
    }
    if std::env::var_os("TVTUNERLINK_REQUIRE_CLIPS").is_some() {
        panic!("missing {}: run ci/make-test-clips.sh", p.display());
    }
    eprintln!("SKIP: {name} missing; run ci/make-test-clips.sh");
    None
}

pub struct Decoded {
    pub frames: Vec<Frame>,
    pub video_packets: usize,
    pub pcm: Vec<Pcm>,
}

/// Decode a whole stream from `reader`: video always, audio of `track` if given.
pub fn decode<R: Read + Send + 'static>(reader: R, track: Option<usize>, mode: HwMode) -> Decoded {
    let mut d = Demuxer::open(reader, Arc::new(AtomicBool::new(false))).expect("open");
    let (codec, params) = d.video().expect("video");
    let mut v = VideoPipeline::new(codec, Some(params), mode, true).expect("decoder");
    let mut a = track.map(|t| {
        assert!(d.select_track(t));
        AudioDecoder::new(d.track_parameters(t).unwrap()).expect("audio decoder")
    });
    let mut out = Decoded {
        frames: Vec::new(),
        video_packets: 0,
        pcm: Vec::new(),
    };
    while let Some(p) = d.read().expect("read") {
        match p.kind {
            PacketKind::Video => {
                out.video_packets += 1;
                out.frames.extend(v.push(&p.packet).expect("video"));
            }
            PacketKind::Audio(_) => {
                if let Some(a) = a.as_mut()
                    && let Ok(pcm) = a.decode(&p.packet)
                {
                    out.pcm.extend(pcm);
                }
            }
        }
    }
    out.frames.extend(v.flush().expect("flush"));
    out
}

pub fn open_file(p: &PathBuf) -> File {
    File::open(p).expect("open clip")
}

/// Delivers a file at a fixed byte rate, like a tuner does.
pub struct Paced {
    inner: File,
    bytes_per_sec: f64,
    start: Option<Instant>,
    sent: u64,
}

impl Paced {
    pub fn new(inner: File, bytes_per_sec: f64) -> Self {
        Self {
            inner,
            bytes_per_sec,
            start: None,
            sent: 0,
        }
    }
}

impl Read for Paced {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = *self.start.get_or_insert_with(Instant::now);
        let allowed = (start.elapsed().as_secs_f64() * self.bytes_per_sec) as u64 + 16 * 1024;
        if self.sent >= allowed {
            let wait = (self.sent - allowed + 1) as f64 / self.bytes_per_sec;
            std::thread::sleep(Duration::from_secs_f64(wait.max(0.001)));
        }
        let n = buf.len().min(16 * 1024);
        let got = self.inner.read(&mut buf[..n])?;
        self.sent += got as u64;
        Ok(got)
    }
}

/// Magnitude of `freq` in one channel of interleaved stereo (Goertzel).
pub fn tone(samples: &[f32], channel: usize, rate: f32, freq: f32) -> f32 {
    let x: Vec<f32> = samples.iter().skip(channel).step_by(2).copied().collect();
    let k = (0.5 + x.len() as f32 * freq / rate).floor();
    let w = 2.0 * std::f32::consts::PI * k / x.len() as f32;
    let c = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for v in &x {
        let s = v + c * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    ((s1 * s1 + s2 * s2 - c * s1 * s2).sqrt()) / x.len() as f32 * 2.0
}
