//! Broadcast audio: AC-3 / E-AC-3 (ATSC) and AAC (some cable channels) to interleaved
//! stereo f32.
//!
//! 5.1 becomes stereo inside FFmpeg's AC-3 decoder (`downmix=stereo`), which uses the
//! centre and surround mix levels the broadcaster put in the bitstream. The output is
//! then always stereo, so a programme switching between 2.0 and 5.1 needs no
//! reconfiguration downstream. AAC has no such option; more than two channels are mixed
//! down here with the ITU-R BS.775 coefficients. Mono is duplicated to both sides.

use ff::ffi;

use crate::deint::to_us;
use crate::{Error, ff};

/// Decoded audio: interleaved stereo samples in -1..1.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Pcm {
    pub rate: u32,
    /// Always 2 (see the module docs).
    pub channels: u16,
    pub samples: Vec<f32>,
    /// Presentation time of the first sample, µs on the stream's clock.
    pub pts_us: Option<i64>,
}

impl Pcm {
    /// Length in µs.
    pub fn duration_us(&self) -> i64 {
        if self.rate == 0 || self.channels == 0 {
            return 0;
        }
        (self.samples.len() / usize::from(self.channels)) as i64 * 1_000_000 / i64::from(self.rate)
    }
}

pub struct AudioDecoder {
    dec: ff::decoder::Audio,
    frame: ff::frame::Audio,
}

// SAFETY: used from one thread at a time (moved, never shared).
unsafe impl Send for AudioDecoder {}

impl AudioDecoder {
    /// Open a decoder for a demuxed audio stream (AC-3, E-AC-3 or AAC).
    pub fn new(params: ff::codec::Parameters) -> Result<Self, Error> {
        crate::init();
        let id = params.id();
        let name = match id {
            ff::codec::Id::AC3 => "AC-3",
            ff::codec::Id::EAC3 => "E-AC-3",
            ff::codec::Id::AAC => "AAC",
            other => return Err(Error::Unsupported(format!("audio {other:?}"))),
        };
        let codec = ff::decoder::find(id).ok_or(Error::NoDecoder(name))?;
        let mut ctx = ff::codec::Context::from_parameters(params)?;
        unsafe {
            (*ctx.as_mut_ptr()).pkt_timebase = ffi::AVRational {
                num: 1,
                den: 90_000,
            };
        }
        let mut opts = ff::Dictionary::new();
        if matches!(id, ff::codec::Id::AC3 | ff::codec::Id::EAC3) {
            opts.set("downmix", "stereo");
        }
        let dec = ctx.decoder().open_as_with(codec, opts)?.audio()?;
        Ok(Self {
            dec,
            frame: ff::frame::Audio::empty(),
        })
    }

    /// Decode one packet (pts in 90 kHz). Corrupt packets give an error the caller may
    /// ignore; the decoder recovers on the next sync frame.
    pub fn decode(&mut self, pkt: &ff::Packet) -> Result<Vec<Pcm>, Error> {
        self.dec.send_packet(pkt)?;
        let mut out = Vec::new();
        while self.dec.receive_frame(&mut self.frame).is_ok() {
            let mut pcm = Pcm {
                rate: self.frame.rate(),
                channels: 2,
                samples: Vec::with_capacity(self.frame.samples() * 2),
                pts_us: self.frame.pts().map(|p| to_us(p, (1, 90_000))),
            };
            append_stereo(&self.frame, &mut pcm.samples);
            if !pcm.samples.is_empty() && pcm.rate > 0 {
                out.push(pcm);
            }
        }
        Ok(out)
    }

    /// Drop decoded samples still inside the decoder (a seek). The decoder stays open.
    pub fn flush(&mut self) {
        self.dec.flush();
    }
}

/// Read sample `i` of plane/buffer `bytes` as f32.
fn read(bytes: &[u8], i: usize, kind: ff::format::Sample) -> f32 {
    use ff::format::Sample as S;
    match kind {
        S::F32(_) => f32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap_or([0; 4])),
        S::I16(_) => {
            f32::from(i16::from_ne_bytes(
                bytes[i * 2..i * 2 + 2].try_into().unwrap_or([0; 2]),
            )) / 32768.0
        }
        S::I32(_) => {
            i32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap_or([0; 4])) as f32
                / 2_147_483_648.0
        }
        _ => 0.0,
    }
}

/// Per-channel (left, right) weights for a downmix to stereo, from the frame's layout.
fn stereo_weights(frame: &ff::frame::Audio) -> Vec<(f32, f32)> {
    use ffi::AVChannel::*;
    let n = usize::from(frame.channels().max(1));
    if n == 1 {
        return vec![(1.0, 1.0)];
    }
    if n == 2 {
        return vec![(1.0, 0.0), (0.0, 1.0)];
    }
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let layout = unsafe { &(*frame.as_ptr()).ch_layout };
    let mut w: Vec<(f32, f32)> = (0..n)
        .map(|i| {
            let ch = unsafe { ffi::av_channel_layout_channel_from_index(layout, i as u32) };
            match ch {
                AV_CHAN_FRONT_LEFT | AV_CHAN_FRONT_LEFT_OF_CENTER => (1.0, 0.0),
                AV_CHAN_FRONT_RIGHT | AV_CHAN_FRONT_RIGHT_OF_CENTER => (0.0, 1.0),
                AV_CHAN_FRONT_CENTER => (H, H),
                AV_CHAN_BACK_LEFT | AV_CHAN_SIDE_LEFT => (H, 0.0),
                AV_CHAN_BACK_RIGHT | AV_CHAN_SIDE_RIGHT => (0.0, H),
                AV_CHAN_BACK_CENTER => (0.5, 0.5),
                _ => (0.0, 0.0), // LFE and the rest are left out, as usual for stereo.
            }
        })
        .collect();
    // Keep a full-scale signal on every channel from clipping.
    let peak = w
        .iter()
        .fold((0.0f32, 0.0f32), |(l, r), (a, b)| (l + a, r + b));
    let norm = 1.0 / peak.0.max(peak.1).max(1.0);
    for x in &mut w {
        *x = (x.0 * norm, x.1 * norm);
    }
    w
}

/// Append a decoded frame as interleaved stereo f32, whatever layout FFmpeg chose.
fn append_stereo(frame: &ff::frame::Audio, out: &mut Vec<f32>) {
    use ff::format::Sample as S;
    use ff::format::sample::Type;
    let kind = frame.format();
    if !matches!(kind, S::F32(_) | S::I16(_) | S::I32(_)) {
        return;
    }
    let n = frame.samples();
    let ch = usize::from(frame.channels().max(1));
    let w = stereo_weights(frame);
    let planar = matches!(
        kind,
        S::F32(Type::Planar) | S::I16(Type::Planar) | S::I32(Type::Planar)
    );
    out.reserve(n * 2);
    for i in 0..n {
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for (c, (wl, wr)) in w.iter().enumerate().take(ch) {
            let v = if planar {
                read(frame.data(c), i, kind)
            } else {
                read(frame.data(0), i * ch + c, kind)
            };
            l += v * wl;
            r += v * wr;
        }
        out.push(l);
        out.push(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_of_pcm() {
        let p = Pcm {
            rate: 48_000,
            channels: 2,
            samples: vec![0.0; 2 * 1536],
            pts_us: None,
        };
        assert_eq!(p.duration_us(), 32_000);
    }
}
