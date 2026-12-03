//! Video decoding: MPEG-2 or H.264 packets in, progressive NV12 [`Frame`]s out.
//!
//! Adapted from nvrlink's decoder, with the changes broadcast TV needs:
//! - **No `AV_CODEC_FLAG_LOW_DELAY`**: on MPEG-2 it makes B-frames behave like P-frames
//!   and the pictures come out in the wrong order. Nothing is gained anyway, because
//!   video waits for the audio clock.
//! - **Hardware first for both codecs** (VA-API / NVDEC on Linux, D3D11VA / DXVA2 on
//!   Windows, VideoToolbox for H.264 on macOS; Apple Silicon has no MPEG-2 decoder).
//!   Software takes over when no device opens, when the decoder doesn't offer the
//!   hardware format, or when the hardware decoder fails before its first picture.
//! - The stream joins mid-GOP: packets are dropped until the first keyframe, and the
//!   open-GOP B-frames that come out before it (they reference a missing picture) too.
//! - Decode errors on a weak signal never reset anything; they are counted.
//! - Every frame goes through [`Deinterlacer`] (`bwdif`, field rate, progressive
//!   pictures untouched), then is packed to NV12 with its SAR.

use std::ffi::c_void;

use ff::ffi;
use ff::format::Pixel;

use crate::deint::Deinterlacer;
use crate::{Codec, ColorSpace, Error, Frame, HwMode, ff};

/// Owned reference to an FFmpeg hardware device context.
struct HwDevice(*mut ffi::AVBufferRef);
// SAFETY: AVBufferRef is reference counted with atomic ops; we only unref it on drop.
unsafe impl Send for HwDevice {}
impl Drop for HwDevice {
    fn drop(&mut self) {
        unsafe { ffi::av_buffer_unref(&mut self.0) };
    }
}

/// A hardware backend to try: FFmpeg device type and a name for logs/UI.
pub type HwCandidate = (ffi::AVHWDeviceType, &'static str);

/// Backends to try for `codec`, in order. `TVTUNERLINK_HWACCEL=vaapi|cuda|videotoolbox|
/// d3d11va|dxva2|none` forces one (or none) for debugging.
pub fn hw_candidates(codec: Codec) -> Vec<HwCandidate> {
    use ffi::AVHWDeviceType::*;
    if let Ok(force) = std::env::var("TVTUNERLINK_HWACCEL") {
        let t = match force.to_ascii_lowercase().as_str() {
            "vaapi" => Some((AV_HWDEVICE_TYPE_VAAPI, "VA-API")),
            "cuda" | "nvdec" => Some((AV_HWDEVICE_TYPE_CUDA, "NVDEC")),
            "videotoolbox" => Some((AV_HWDEVICE_TYPE_VIDEOTOOLBOX, "VideoToolbox")),
            "d3d11va" => Some((AV_HWDEVICE_TYPE_D3D11VA, "D3D11VA")),
            "dxva2" => Some((AV_HWDEVICE_TYPE_DXVA2, "DXVA2")),
            _ => None,
        };
        return t.into_iter().collect();
    }
    if cfg!(target_os = "macos") {
        // VideoToolbox has no MPEG-2 decoder on Apple Silicon: software is the macOS path.
        match codec {
            Codec::H264 => vec![(AV_HWDEVICE_TYPE_VIDEOTOOLBOX, "VideoToolbox")],
            Codec::Mpeg2 => vec![],
        }
    } else if cfg!(target_os = "windows") {
        vec![
            (AV_HWDEVICE_TYPE_D3D11VA, "D3D11VA"),
            (AV_HWDEVICE_TYPE_DXVA2, "DXVA2"),
        ]
    } else {
        vec![
            (AV_HWDEVICE_TYPE_VAAPI, "VA-API"),
            (AV_HWDEVICE_TYPE_CUDA, "NVDEC"),
        ]
    }
}

/// `get_format` callback: pick the hardware format stored in `opaque`, else the first
/// software format FFmpeg offers (which makes the decoder fall back to software). FFmpeg
/// also calls this again without the hardware format when the hwaccel fails to start.
unsafe extern "C" fn get_hw_format(
    s: *mut ffi::AVCodecContext,
    fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    unsafe {
        let want = (*s).opaque as isize as i32;
        let mut p = fmts;
        let mut first_sw = ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        while *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as i32 == want {
                return *p;
            }
            let desc = ffi::av_pix_fmt_desc_get(*p);
            let is_hw =
                !desc.is_null() && ((*desc).flags & ffi::AV_PIX_FMT_FLAG_HWACCEL as u64) != 0;
            if !is_hw && first_sw == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                first_sw = *p;
            }
            p = p.add(1);
        }
        log::info!("hardware format not offered by the decoder; using software");
        first_sw
    }
}

unsafe fn find_hw_pix_fmt(
    codec: *const ffi::AVCodec,
    dev: ffi::AVHWDeviceType,
) -> Option<ffi::AVPixelFormat> {
    let mut i = 0;
    loop {
        let cfg = unsafe { ffi::avcodec_get_hw_config(codec, i) };
        if cfg.is_null() {
            return None;
        }
        let cfg = unsafe { &*cfg };
        if cfg.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
            && cfg.device_type == dev
        {
            return Some(cfg.pix_fmt);
        }
        i += 1;
    }
}

/// A hardware decoder is replaced by a software one after this many failed packets in a
/// row with no picture in between: before its first picture (a driver that claims MPEG-2
/// but can't decode it)…
pub const HW_GIVE_UP_AT_START: u32 = 10;
/// …or later (a driver that fails mid-stream, e.g. on an SD↔HD switch). About 2 s of
/// pictures: a weak signal on a working decoder still yields pictures in between, so it
/// never gets here.
pub const HW_GIVE_UP_LATER: u32 = 60;

/// The FFmpeg decoder plus its hardware setup. Outputs software frames (hardware frames
/// are downloaded, keeping pts, interlace flags and colour info).
struct Decoder {
    dec: ff::decoder::Video,
    _hw_device: Option<HwDevice>,
    hw_fmt: Option<ffi::AVPixelFormat>,
    hw_name: Option<&'static str>,
    raw: ff::frame::Video,
}

// SAFETY: used from one thread at a time (moved, never shared).
unsafe impl Send for Decoder {}

impl Decoder {
    fn open(
        codec: Codec,
        params: Option<ff::codec::Parameters>,
        candidates: &[HwCandidate],
    ) -> Result<Self, Error> {
        crate::init();
        let id = match codec {
            Codec::Mpeg2 => ff::codec::Id::MPEG2VIDEO,
            Codec::H264 => ff::codec::Id::H264,
        };
        let av_codec = ff::decoder::find(id).ok_or(Error::NoDecoder(codec.name()))?;
        let mut ctx = match params {
            Some(p) => ff::codec::Context::from_parameters(p)?,
            None => ff::codec::Context::new_with_codec(av_codec),
        };
        ctx.set_time_base(ff::Rational(1, 90_000));
        let mut hw_device = None;
        let mut hw_fmt = None;
        let mut hw_name = None;
        unsafe {
            let p = ctx.as_mut_ptr();
            (*p).pkt_timebase = ffi::AVRational {
                num: 1,
                den: 90_000,
            };
            for &(dev_type, name) in candidates {
                let Some(fmt) = find_hw_pix_fmt(av_codec.as_ptr(), dev_type) else {
                    continue;
                };
                let mut buf: *mut ffi::AVBufferRef = std::ptr::null_mut();
                let r = ffi::av_hwdevice_ctx_create(
                    &mut buf,
                    dev_type,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    0,
                );
                if r < 0 || buf.is_null() {
                    log::info!("{name} not available ({r})");
                    continue;
                }
                (*p).hw_device_ctx = ffi::av_buffer_ref(buf);
                (*p).opaque = fmt as i32 as isize as *mut c_void;
                (*p).get_format = Some(get_hw_format);
                hw_device = Some(HwDevice(buf));
                hw_fmt = Some(fmt);
                hw_name = Some(name);
                break;
            }
            if hw_fmt.is_none() {
                // Software: slice threads for MPEG-2 (frame threads gain little there),
                // frame + slice threads for H.264, which is heavier.
                (*p).thread_count = std::thread::available_parallelism()
                    .map(|n| n.get().min(4) as i32)
                    .unwrap_or(2);
                (*p).thread_type = match codec {
                    Codec::Mpeg2 => ffi::FF_THREAD_SLICE,
                    Codec::H264 => ffi::FF_THREAD_FRAME | ffi::FF_THREAD_SLICE,
                };
            }
        }
        let dec = ctx.decoder().open_as(av_codec)?.video()?;
        Ok(Self {
            dec,
            _hw_device: hw_device,
            hw_fmt,
            hw_name,
            raw: ff::frame::Video::empty(),
        })
    }

    fn send(&mut self, pkt: &ff::Packet, out: &mut Vec<ff::frame::Video>) -> Result<(), Error> {
        match self.dec.send_packet(pkt) {
            Ok(()) => {}
            Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => {
                self.drain(out)?;
                self.dec.send_packet(pkt)?;
            }
            Err(e) => return Err(e.into()),
        }
        self.drain(out)
    }

    fn drain(&mut self, out: &mut Vec<ff::frame::Video>) -> Result<(), Error> {
        loop {
            match self.dec.receive_frame(&mut self.raw) {
                Ok(()) => out.push(self.download()?),
                Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => {
                    return Ok(());
                }
                Err(ff::Error::Eof) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// A software copy of the frame just decoded (downloaded if it is a hardware frame).
    fn download(&mut self) -> Result<ff::frame::Video, Error> {
        let raw_fmt: ffi::AVPixelFormat = self.raw.format().into();
        if Some(raw_fmt) != self.hw_fmt {
            return Ok(std::mem::replace(&mut self.raw, ff::frame::Video::empty()));
        }
        let mut sw = ff::frame::Video::empty();
        unsafe {
            let r = ffi::av_hwframe_transfer_data(sw.as_mut_ptr(), self.raw.as_ptr(), 0);
            if r < 0 {
                return Err(Error::HwTransfer(r));
            }
            // pts, the interlaced / top-field-first flags, SAR and colour info.
            ffi::av_frame_copy_props(sw.as_mut_ptr(), self.raw.as_ptr());
        }
        Ok(sw)
    }
}

/// Decode → deinterlace → NV12, with the keyframe gate and the hardware fallback.
pub struct VideoPipeline {
    codec: Codec,
    params: Option<ff::codec::Parameters>,
    dec: Decoder,
    deint: Deinterlacer,
    scaler: Option<(ff::software::scaling::Context, Pixel, u32, u32)>,
    /// PTS (90 kHz) of the first keyframe fed; earlier output is open-GOP leftovers.
    first_key_pts: Option<i64>,
    seen_key: bool,
    /// After a seek, feed the first video packet even when FFmpeg left the key
    /// flag unset. Broadcast TS often sets that flag only on the random-access
    /// bit, so waiting for it skips to the next flagged packet.
    accept_unflagged: bool,
    frames_out: u64,
    errors_since_frame: u32,
    errors_total: u64,
    /// Hardware decoding was given up for software during this stream.
    fell_back: bool,
    /// Test hook: fail this many packets as if the hardware decoder rejected them.
    inject_failures: u32,
    /// Test hook: treat the (software) decoder as hardware, so the fallback runs anywhere.
    pretend_hw: bool,
}

// SAFETY: as `Decoder`; the scaler and filter graph are only touched by the owning thread.
unsafe impl Send for VideoPipeline {}

impl VideoPipeline {
    /// `params` are the stream's codec parameters from the demuxer (None in unit tests
    /// that feed raw packets). `deinterlace` false is the debug escape hatch.
    pub fn new(
        codec: Codec,
        params: Option<ff::codec::Parameters>,
        mode: HwMode,
        deinterlace: bool,
    ) -> Result<Self, Error> {
        let candidates = match mode {
            HwMode::Auto => hw_candidates(codec),
            HwMode::Off => Vec::new(),
        };
        Self::with_candidates(codec, params, &candidates, deinterlace)
    }

    /// Like [`VideoPipeline::new`] with an explicit list of hardware backends to try
    /// (tests use it to exercise the fallback).
    pub fn with_candidates(
        codec: Codec,
        params: Option<ff::codec::Parameters>,
        candidates: &[HwCandidate],
        deinterlace: bool,
    ) -> Result<Self, Error> {
        let dec = Decoder::open(codec, params.clone(), candidates)?;
        if let Some(n) = dec.hw_name {
            log::info!("{} decoding with {n}", codec.name());
        }
        Ok(Self {
            codec,
            params,
            dec,
            deint: Deinterlacer::new(deinterlace),
            scaler: None,
            first_key_pts: None,
            seen_key: false,
            accept_unflagged: false,
            frames_out: 0,
            errors_since_frame: 0,
            errors_total: 0,
            fell_back: false,
            inject_failures: 0,
            pretend_hw: false,
        })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// The hardware backend in use, if any.
    pub fn hw_backend(&self) -> Option<&'static str> {
        self.dec.hw_name
    }

    /// Packets the decoder rejected so far (weak signal).
    pub fn errors(&self) -> u64 {
        self.errors_total
    }

    /// True once hardware decoding was given up for software on this stream.
    pub fn fell_back_to_software(&self) -> bool {
        self.fell_back
    }

    /// Test hook: make the next `packets` packets fail as a broken hardware decoder's
    /// would, and treat this decoder as hardware, so the software fallback can be tested
    /// on machines without the hardware. Not for production use.
    #[doc(hidden)]
    pub fn inject_hw_failures_for_test(&mut self, packets: u32) {
        self.inject_failures = packets;
        self.pretend_hw = true;
    }

    /// Feed one demuxed packet (pts/dts in 90 kHz). Returns the frames now ready, in
    /// presentation order. Decode errors are counted, not returned: a weak signal must
    /// not stop playback. Errors are only for broken setups (filter graph, transfer).
    pub fn push(&mut self, pkt: &ff::Packet) -> Result<Vec<Frame>, Error> {
        // A seek that did not land on an I-frame: try this packet once. If the
        // decoder rejects it, go back to waiting for a flagged key, instead of
        // treating every following P-frame as part of a picture that never starts.
        let forced = !self.seen_key && self.accept_unflagged && !pkt.is_key();
        if !self.seen_key {
            if pkt.is_key() || self.accept_unflagged {
                self.seen_key = true;
                self.first_key_pts = pkt.pts();
                self.accept_unflagged = false;
            } else {
                return Ok(Vec::new());
            }
        }
        let mut raw = Vec::new();
        let sent = if self.inject_failures > 0 {
            self.inject_failures -= 1;
            Err(Error::HwTransfer(-1))
        } else {
            self.dec.send(pkt, &mut raw)
        };
        if let Err(e) = sent {
            self.errors_total += 1;
            self.errors_since_frame += 1;
            if self.errors_total == 1 {
                log::debug!(
                    "{} decode error (counting, not stopping): {e}",
                    self.codec.name()
                );
            }
            let limit = if self.frames_out == 0 {
                HW_GIVE_UP_AT_START
            } else {
                HW_GIVE_UP_LATER
            };
            if (self.dec.hw_fmt.is_some() || self.pretend_hw) && self.errors_since_frame >= limit {
                log::warn!(
                    "{} hardware decoding ({}) failed {} packets in a row; switching to software",
                    self.codec.name(),
                    self.dec.hw_name.unwrap_or("test"),
                    self.errors_since_frame
                );
                self.dec = Decoder::open(self.codec, self.params.clone(), &[])?;
                self.pretend_hw = false;
                self.inject_failures = 0;
                self.fell_back = true;
                // The new decoder starts at the next keyframe (at most a GOP away).
                self.seen_key = false;
                self.first_key_pts = None;
                self.errors_since_frame = 0;
            }
        }
        let out = self.finish(raw)?;
        if forced && out.is_empty() && self.errors_since_frame > 0 {
            self.seen_key = false;
            self.first_key_pts = None;
        }
        Ok(out)
    }

    /// Drop pictures still inside the decoder (a seek). `avcodec_flush_buffers`, not an
    /// end-of-stream drain, so the hardware decoder stays open. The next keyframe
    /// starts a new run; if that decoder then keeps failing, the usual software
    /// fallback replaces it.
    pub fn discard(&mut self) {
        self.dec.dec.flush();
        self.deint.reset();
        self.seen_key = false;
        self.first_key_pts = None;
        self.errors_since_frame = 0;
        self.accept_unflagged = true;
    }

    /// End of stream: the frames still inside the decoder and the deinterlacer.
    pub fn flush(&mut self) -> Result<Vec<Frame>, Error> {
        let mut raw = Vec::new();
        if self.dec.dec.send_eof().is_ok() {
            let _ = self.dec.drain(&mut raw);
        }
        let mut out = self.finish(raw)?;
        for f in self.deint.flush()? {
            out.push(self.pack(&f.frame, f.pts_us, f.deinterlaced)?);
        }
        Ok(out)
    }

    fn finish(&mut self, raw: Vec<ff::frame::Video>) -> Result<Vec<Frame>, Error> {
        let mut out = Vec::new();
        for f in raw {
            // Open-GOP B-frames decoded before the first keyframe's picture are garbage.
            if let (Some(k), Some(p)) = (self.first_key_pts, f.pts())
                && p < k
            {
                continue;
            }
            self.errors_since_frame = 0;
            for d in self.deint.push(&f)? {
                out.push(self.pack(&d.frame, d.pts_us, d.deinterlaced)?);
            }
        }
        self.frames_out += out.len() as u64;
        Ok(out)
    }

    fn pack(
        &mut self,
        f: &ff::frame::Video,
        pts_us: Option<i64>,
        deinterlaced: bool,
    ) -> Result<Frame, Error> {
        let (w, h) = (f.width(), f.height());
        let fmt = f.format();
        let full_range = f.color_range() == ff::color::Range::JPEG || fmt == Pixel::YUVJ420P;
        let color = match f.color_space() {
            ff::color::Space::BT709 => ColorSpace::Bt709,
            ff::color::Space::BT470BG | ff::color::Space::SMPTE170M => ColorSpace::Bt601,
            _ if h >= 720 => ColorSpace::Bt709,
            _ => ColorSpace::Bt601,
        };
        let sar = f.aspect_ratio();
        let sar = if sar.numerator() > 0 && sar.denominator() > 0 {
            (sar.numerator() as u32, sar.denominator() as u32)
        } else {
            (1, 1)
        };
        let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
        let mut frame = Frame {
            width: w,
            height: h,
            y: Vec::with_capacity(w as usize * h as usize),
            uv: Vec::with_capacity(cw * ch * 2),
            color,
            full_range,
            pts_us,
            sar,
            hw: self.dec.hw_fmt.is_some(),
            deinterlaced,
        };
        match fmt {
            Pixel::NV12 => {
                copy_plane(f, 0, w as usize, h as usize, &mut frame.y);
                copy_plane(f, 1, cw * 2, ch, &mut frame.uv);
            }
            Pixel::YUV420P | Pixel::YUVJ420P => {
                copy_plane(f, 0, w as usize, h as usize, &mut frame.y);
                let (us, vs) = (f.stride(1), f.stride(2));
                let (ud, vd) = (f.data(1), f.data(2));
                for row in 0..ch {
                    let (u, v) = (&ud[row * us..row * us + cw], &vd[row * vs..row * vs + cw]);
                    for i in 0..cw {
                        frame.uv.push(u[i]);
                        frame.uv.push(v[i]);
                    }
                }
            }
            other => {
                // Anything else (10-bit, 4:2:2, …): convert to NV12 with swscale.
                let rebuild = !matches!(&self.scaler, Some((_, p, sw, sh)) if *p == other && *sw == w && *sh == h);
                if rebuild {
                    let ctx = ff::software::scaling::Context::get(
                        other,
                        w,
                        h,
                        Pixel::NV12,
                        w,
                        h,
                        ff::software::scaling::Flags::BILINEAR,
                    )?;
                    self.scaler = Some((ctx, other, w, h));
                }
                let mut conv = ff::frame::Video::empty();
                if let Some((s, ..)) = self.scaler.as_mut() {
                    s.run(f, &mut conv)?;
                }
                copy_plane(&conv, 0, w as usize, h as usize, &mut frame.y);
                copy_plane(&conv, 1, cw * 2, ch, &mut frame.uv);
            }
        }
        Ok(frame)
    }
}

fn copy_plane(
    f: &ff::frame::Video,
    plane: usize,
    row_bytes: usize,
    rows: usize,
    dst: &mut Vec<u8>,
) {
    let stride = f.stride(plane);
    let data = f.data(plane);
    for r in 0..rows {
        dst.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
    }
}
