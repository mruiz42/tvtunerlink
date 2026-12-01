//! Tracks plus decode/deinterlace statistics of a TS file:
//!
//!     cargo run -p video --example tsinfo -- testdata/clips/mpeg2_1080i_ac3_51.ts

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use video::{Demuxer, HwMode, PacketKind, VideoPipeline};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).ok_or("usage: tsinfo <file.ts>")?;
    let mut d = Demuxer::open(
        std::fs::File::open(&path)?,
        Arc::new(AtomicBool::new(false)),
    )?;
    let (codec, params) = d.video().ok_or("no video")?;
    println!("video: {}", codec.name());
    for (i, t) in d.tracks().iter().enumerate() {
        println!(
            "audio {i}: {} {}ch lang={} {}",
            t.codec,
            t.channels,
            t.language.as_deref().unwrap_or("-"),
            if t.visual_impaired {
                "(described video)"
            } else {
                ""
            }
        );
    }
    let mut v = VideoPipeline::new(codec, Some(params), HwMode::Auto, true)?;
    let t0 = Instant::now();
    let (mut pics, mut interlaced, mut frames) = (0usize, 0usize, Vec::new());
    while let Some(p) = d.read()? {
        if p.kind == PacketKind::Video {
            pics += 1;
            for f in v.push(&p.packet)? {
                interlaced += usize::from(f.deinterlaced);
                frames.push((f.pts_us.unwrap_or(0), f.width, f.height));
            }
        }
    }
    for f in v.flush()? {
        frames.push((f.pts_us.unwrap_or(0), f.width, f.height));
    }
    let span = |n: usize, first: i64, last: i64| {
        (n.saturating_sub(1)) as f64 / ((last - first) as f64 / 1e6)
    };
    let out_fps = span(frames.len(), frames[0].0, frames[frames.len() - 1].0);
    let in_fps = out_fps * pics as f64 / frames.len() as f64;
    println!(
        "in {in_fps:.2}{} → out {out_fps:.2}p progressive ({pics} pictures → {} frames, {}x{}, {} decode errors, hw {}, {:.2} s)",
        if interlaced > 0 { "i" } else { "p" },
        frames.len(),
        frames[0].1,
        frames[0].2,
        v.errors(),
        v.hw_backend().unwrap_or("none"),
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}
