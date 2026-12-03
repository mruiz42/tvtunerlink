//! Deinterlacing with FFmpeg's `bwdif` on the CPU, at field rate.
//!
//! Broadcast HD is 1080i and SD 480i. `bwdif=mode=send_field` turns each interlaced
//! picture into two progressive frames (29.97i → 59.94p), and `deint=interlaced` passes
//! progressive pictures (720p, or progressive parts of a mixed stream) through untouched.
//! `bwdif` only takes planar YUV, so `format=yuv420p` comes first; for hardware NV12
//! frames FFmpeg inserts the `scale` conversion itself.
//!
//! The graph is rebuilt when the picture format changes (a programme switching between
//! 1080i and 480i). `bwdif` halves the time base; output PTS are converted to µs here.

use std::collections::VecDeque;

use ff::format::Pixel;

use crate::{Error, ff};

/// The source's 90 kHz clock.
const IN_TB: (i32, i32) = (1, 90_000);

/// One output frame.
pub struct Deinterlaced {
    pub frame: ff::frame::Video,
    pub pts_us: Option<i64>,
    /// The source picture was interlaced (so this is one deinterlaced field).
    pub deinterlaced: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Key {
    w: u32,
    h: u32,
    fmt: Pixel,
    sar: (i32, i32),
}

struct Graph {
    graph: ff::filter::Graph,
    key: Key,
}

pub struct Deinterlacer {
    enabled: bool,
    graph: Option<Graph>,
    /// (input pts, was interlaced) of recent inputs, to label outputs.
    recent: VecDeque<(i64, bool)>,
    out: ff::frame::Video,
}

// SAFETY: the filter graph is only used by the thread that owns this value.
unsafe impl Send for Deinterlacer {}

/// pts × time base → µs, without overflow.
pub fn to_us(pts: i64, tb: (i32, i32)) -> i64 {
    (i128::from(pts) * i128::from(tb.0) * 1_000_000 / i128::from(tb.1.max(1))) as i64
}

impl Deinterlacer {
    /// Drop the graph (a seek). The next picture builds a new one.
    pub fn reset(&mut self) {
        self.graph = None;
        self.recent.clear();
    }

    /// `enabled` false passes every frame through (debug escape hatch).
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            graph: None,
            recent: VecDeque::new(),
            out: ff::frame::Video::empty(),
        }
    }

    fn key_of(f: &ff::frame::Video) -> Key {
        let sar = f.aspect_ratio();
        let sar = if sar.numerator() > 0 && sar.denominator() > 0 {
            (sar.numerator(), sar.denominator())
        } else {
            (1, 1)
        };
        Key {
            w: f.width(),
            h: f.height(),
            fmt: f.format(),
            sar,
        }
    }

    fn build(key: Key) -> Result<Graph, Error> {
        let fail = |what: &str, e: ff::Error| Error::Filter(format!("{what}: {e}"));
        let mut graph = ff::filter::Graph::new();
        let fmt: ff::ffi::AVPixelFormat = key.fmt.into();
        let args = format!(
            "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect={}/{}",
            key.w, key.h, fmt as i32, IN_TB.0, IN_TB.1, key.sar.0, key.sar.1
        );
        let buffer = ff::filter::find("buffer").ok_or(Error::Filter("no buffer".into()))?;
        let sink = ff::filter::find("buffersink").ok_or(Error::Filter("no buffersink".into()))?;
        graph
            .add(&buffer, "in", &args)
            .map_err(|e| fail("buffer", e))?;
        graph
            .add(&sink, "out", "")
            .map_err(|e| fail("buffersink", e))?;
        graph
            .output("in", 0)
            .and_then(|p| p.input("out", 0))
            .and_then(|p| {
                p.parse("format=yuv420p,bwdif=mode=send_field:parity=auto:deint=interlaced")
            })
            .map_err(|e| fail("bwdif", e))?;
        graph.validate().map_err(|e| fail("validate", e))?;
        Ok(Graph { graph, key })
    }

    /// Feed one decoded picture; returns the frames ready (0, 1 or 2; `bwdif` holds one
    /// picture back to look ahead).
    pub fn push(&mut self, f: &ff::frame::Video) -> Result<Vec<Deinterlaced>, Error> {
        let interlaced = f.is_interlaced();
        if !self.enabled {
            let mut copy = ff::frame::Video::empty();
            unsafe {
                ff::ffi::av_frame_ref(copy.as_mut_ptr(), f.as_ptr());
            }
            return Ok(vec![Deinterlaced {
                pts_us: f.pts().map(|p| to_us(p, IN_TB)),
                frame: copy,
                deinterlaced: false,
            }]);
        }
        let key = Self::key_of(f);
        let mut out = Vec::new();
        if self.graph.as_ref().is_some_and(|g| g.key != key) {
            // Format change: get the old graph's last frames out, then start over.
            out.extend(self.flush()?);
        }
        if self.graph.is_none() {
            self.graph = Some(Self::build(key)?);
        }
        if let Some(p) = f.pts() {
            self.recent.push_back((p, interlaced));
            while self.recent.len() > 8 {
                self.recent.pop_front();
            }
        }
        let g = self.graph.as_mut().expect("built above");
        g.graph
            .get("in")
            .ok_or(Error::Filter("no input".into()))?
            .source()
            .add(f)
            .map_err(|e| Error::Filter(format!("feed: {e}")))?;
        out.extend(self.drain()?);
        Ok(out)
    }

    /// Frames still held by the graph (end of stream or format change). Drops the graph.
    pub fn flush(&mut self) -> Result<Vec<Deinterlaced>, Error> {
        let Some(g) = self.graph.as_mut() else {
            return Ok(Vec::new());
        };
        if let Some(mut src) = g.graph.get("in") {
            let _ = src.source().flush();
        }
        let out = self.drain()?;
        self.graph = None;
        Ok(out)
    }

    fn drain(&mut self) -> Result<Vec<Deinterlaced>, Error> {
        let mut out = Vec::new();
        let Some(g) = self.graph.as_mut() else {
            return Ok(out);
        };
        let Some(mut sink_ctx) = g.graph.get("out") else {
            return Ok(out);
        };
        let mut sink = sink_ctx.sink();
        let tb = sink.time_base();
        let tb = (tb.numerator(), tb.denominator());
        while sink.frame(&mut self.out).is_ok() {
            let pts = self.out.pts();
            // bwdif's output clock runs at twice the input's: map back to the source picture.
            let src_interlaced = pts
                .map(|p| {
                    let in_ticks = to_us(p, tb) * 90 / 1000;
                    self.recent
                        .iter()
                        .rev()
                        .find(|(ip, _)| *ip <= in_ticks + 1)
                        .is_some_and(|(_, i)| *i)
                })
                .unwrap_or(false);
            out.push(Deinterlaced {
                pts_us: pts.map(|p| to_us(p, tb)),
                frame: std::mem::replace(&mut self.out, ff::frame::Video::empty()),
                deinterlaced: src_interlaced,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_time_bases() {
        assert_eq!(to_us(90_000, (1, 90_000)), 1_000_000);
        assert_eq!(to_us(3003, (1, 180_000)), 16_683);
        // Near the 33-bit wrap, unwrapped beyond it: no overflow.
        assert_eq!(to_us(1 << 34, (1, 90_000)), 190_887_435_377);
    }
}
