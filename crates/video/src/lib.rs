//! tvtunerlink's video engine: MPEG-TS bytes in, timed NV12 frames and stereo PCM out.
//!
//! - [`demux`]: libavformat's `mpegts` demuxer fed through custom I/O (the app does the
//!   HTTP itself), with a bounded probe, the audio-track list and PTS unwrapping.
//! - [`decoder`]: MPEG-2 / H.264 decoding, hardware first (VA-API, D3D11VA/DXVA2,
//!   VideoToolbox for H.264) with software fallback, then [`deint`] (`bwdif`) and NV12.
//! - [`audio`]: AC-3 / E-AC-3 / AAC to interleaved stereo f32 (5.1 downmixed).
//! - [`sync`]: the audio-led clock, the audio ring with drift control, the frame picker.
//! - [`player`]: the threads that tie it together for one playing channel.
//!
//! Headless: nothing here knows about the GUI, so all of it runs in tests.

use std::sync::Once;

pub use ffmpeg_next as ff;

pub mod audio;
pub mod decoder;
pub mod deint;
pub mod demux;
pub mod player;
pub mod sync;

pub use audio::{AudioDecoder, Pcm};
pub use decoder::VideoPipeline;
pub use demux::{DemuxPacket, Demuxer, PacketKind, Track};
pub use player::{Player, PlayerEvent, PlayerOpts, StopReason};
pub use sync::{AudioOut, ClockMode, Presenter};

/// Video codec of a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Mpeg2,
    H264,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::Mpeg2 => "MPEG-2",
            Codec::H264 => "H.264",
        }
    }
}

/// Whether to try hardware decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwMode {
    Auto,
    Off,
}

/// YUV → RGB matrix to use for a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSpace {
    Bt601,
    Bt709,
}

/// A decoded, progressive picture in tightly packed NV12.
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// `width * height` luma bytes.
    pub y: Vec<u8>,
    /// `chroma_width() * chroma_height()` interleaved Cb,Cr pairs (2 bytes each).
    pub uv: Vec<u8>,
    pub color: ColorSpace,
    pub full_range: bool,
    /// Presentation time in µs on the stream's clock (unwrapped).
    pub pts_us: Option<i64>,
    /// Sample (pixel) aspect ratio; (1, 1) when unknown.
    pub sar: (u32, u32),
    /// True when the frame came out of a hardware decoder.
    pub hw: bool,
    /// True when the source picture was interlaced and this frame is one deinterlaced field.
    pub deinterlaced: bool,
}

impl Frame {
    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }
    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }
    /// Width / height as displayed (SAR applied), e.g. 16/9 for 720×480 with SAR 32:27.
    pub fn display_aspect(&self) -> f32 {
        let (n, d) = if self.sar.0 == 0 || self.sar.1 == 0 {
            (1, 1)
        } else {
            self.sar
        };
        (self.width as f32 * n as f32) / (self.height.max(1) as f32 * d as f32)
    }
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("size", &(self.width, self.height))
            .field("pts_us", &self.pts_us)
            .field("sar", &self.sar)
            .field("hw", &self.hw)
            .field("deinterlaced", &self.deinterlaced)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ffmpeg: {0}")]
    Ffmpeg(#[from] ff::Error),
    #[error("no {0} decoder in this FFmpeg build")]
    NoDecoder(&'static str),
    #[error("unsupported codec {0}")]
    Unsupported(String),
    #[error("no video in this stream")]
    NoVideo,
    #[error("copying a frame out of the hardware decoder failed ({0})")]
    HwTransfer(i32),
    #[error("deinterlacer: {0}")]
    Filter(String),
}

static INIT: Once = Once::new();

/// Initialise FFmpeg once (quiet logging: weak-signal streams make the decoders chatty).
pub fn init() {
    INIT.call_once(|| {
        let _ = ff::init();
        ff::util::log::set_level(ff::util::log::Level::Fatal);
    });
}

/// What this FFmpeg build lacks of what tvtunerlink needs (empty when complete):
/// decoders, parsers, the `mpegts` demuxer and the deinterlace filters.
pub fn capabilities() -> Vec<String> {
    use std::ffi::CString;
    init();
    let mut missing = Vec::new();
    for (id, name) in [
        (ff::codec::Id::MPEG2VIDEO, "decoder mpeg2video"),
        (ff::codec::Id::H264, "decoder h264"),
        (ff::codec::Id::AC3, "decoder ac3"),
        (ff::codec::Id::EAC3, "decoder eac3"),
        (ff::codec::Id::AAC, "decoder aac"),
    ] {
        if ff::decoder::find(id).is_none() {
            missing.push(name.to_string());
        }
    }
    let parsers = unsafe {
        let mut names = Vec::new();
        let mut opaque = std::ptr::null_mut();
        loop {
            let p = ff::ffi::av_parser_iterate(&mut opaque);
            if p.is_null() {
                break;
            }
            for id in (*p).codec_ids {
                names.push(id);
            }
        }
        names
    };
    for (id, name) in [
        (
            ff::ffi::AVCodecID::AV_CODEC_ID_MPEG2VIDEO,
            "parser mpegvideo",
        ),
        (ff::ffi::AVCodecID::AV_CODEC_ID_H264, "parser h264"),
        (ff::ffi::AVCodecID::AV_CODEC_ID_AC3, "parser ac3"),
        (ff::ffi::AVCodecID::AV_CODEC_ID_AAC, "parser aac"),
    ] {
        if !parsers.contains(&id) {
            missing.push(name.to_string());
        }
    }
    let ts = CString::new("mpegts").expect("no NUL");
    if unsafe { ff::ffi::av_find_input_format(ts.as_ptr()) }.is_null() {
        missing.push("demuxer mpegts".into());
    }
    for f in ["buffer", "buffersink", "format", "scale", "bwdif"] {
        if ff::filter::find(f).is_none() {
            missing.push(format!("filter {f}"));
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_ffmpeg_has_everything_when_required() {
        let missing = capabilities();
        if std::env::var_os("TVTUNERLINK_REQUIRE_FFMPEG").is_some() {
            assert!(missing.is_empty(), "FFmpeg build lacks: {missing:?}");
        } else if !missing.is_empty() {
            eprintln!("note: this FFmpeg lacks {missing:?}");
        }
    }

    #[test]
    fn display_aspect_applies_sar() {
        let f = Frame {
            width: 720,
            height: 480,
            y: vec![],
            uv: vec![],
            color: ColorSpace::Bt601,
            full_range: false,
            pts_us: None,
            sar: (32, 27),
            hw: false,
            deinterlaced: false,
        };
        assert!((f.display_aspect() - 16.0 / 9.0).abs() < 1e-4);
    }
}
