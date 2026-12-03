//! MPEG-TS demuxing with libavformat's `mpegts`, fed from any `Read` through custom I/O.
//!
//! The app does the HTTP itself (see `tvtunerlink-core::stream`), so FFmpeg keeps
//! `--disable-network` and needs no protocols; tests feed files through the same path.
//!
//! Opening is **bounded**: libavformat's defaults would read about 5 MB / 5 s before
//! playing anything. The PMT already names the codecs, so 256 KB / 0.5 s is enough; if a
//! stream needs more, [`Demuxer::open`] retries once with 2 MB / 2 s over the same bytes.
//!
//! Audio streams that aren't the chosen track are discarded (`AVDISCARD_ALL`), as are
//! data streams (SCTE-35 etc.). PTS are unwrapped to i64 (the 33-bit counter wraps every
//! 26.5 h); libavformat corrects most wraps itself, this is the safety net.

use std::io::{Read, Seek};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ff::ffi;

use crate::{Codec, Error, ff};

/// One audio track of the channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// Index of the stream in the container.
    pub stream: usize,
    /// ISO 639 code from the PMT, e.g. `eng`.
    pub language: Option<String>,
    /// Marked as described video (audio description) for the visually impaired.
    pub visual_impaired: bool,
    pub hearing_impaired: bool,
    /// e.g. `AC-3`.
    pub codec: String,
    pub channels: u16,
}

/// What a packet belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketKind {
    Video,
    /// Audio of this track (index into [`Demuxer::tracks`]).
    Audio(usize),
}

pub struct DemuxPacket {
    pub kind: PacketKind,
    /// pts/dts in 90 kHz, unwrapped.
    pub packet: ff::Packet,
}

/// Undo the 33-bit wrap of MPEG timestamps: keeps values continuous across it.
#[derive(Debug, Default, Clone)]
pub struct PtsUnwrap {
    last: Option<i64>,
    offset: i64,
}

const WRAP: i64 = 1 << 33;

impl PtsUnwrap {
    pub fn unwrap(&mut self, pts: i64) -> i64 {
        let mut v = pts + self.offset;
        if let Some(last) = self.last {
            let d = v - last;
            if d < -WRAP / 2 {
                self.offset += WRAP;
                v += WRAP;
            } else if d > WRAP / 2 {
                self.offset -= WRAP;
                v -= WRAP;
            }
        }
        self.last = Some(v);
        v
    }
}

/// Probe limits for the first attempt, and the retry.
const PROBE: [(u32, u32); 2] = [(262_144, 500_000), (2_000_000, 2_000_000)];

/// Keeps the bytes read during the first probe, so a retry can see them again.
struct Replay<R> {
    inner: R,
    record: Option<Vec<u8>>,
    replay: Vec<u8>,
    pos: usize,
}

impl<R: Read> Read for Replay<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.replay.len() {
            let n = buf.len().min(self.replay.len() - self.pos);
            buf[..n].copy_from_slice(&self.replay[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        let n = self.inner.read(buf)?;
        if let Some(r) = self.record.as_mut() {
            r.extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }
}

pub struct Demuxer {
    input: ff::format::context::Input,
    video: Option<(usize, Codec)>,
    tracks: Vec<Track>,
    selected: Option<usize>,
    unwrap: Vec<PtsUnwrap>,
    nb_streams: usize,
    tracks_changed: bool,
}

// SAFETY: the format context and its custom I/O are only used by the owning thread.
unsafe impl Send for Demuxer {}

fn codec_of(id: ff::codec::Id) -> Option<Codec> {
    match id {
        ff::codec::Id::MPEG2VIDEO => Some(Codec::Mpeg2),
        ff::codec::Id::H264 => Some(Codec::H264),
        _ => None,
    }
}

fn audio_name(id: ff::codec::Id) -> Option<&'static str> {
    match id {
        ff::codec::Id::AC3 => Some("AC-3"),
        ff::codec::Id::EAC3 => Some("E-AC-3"),
        ff::codec::Id::AAC => Some("AAC"),
        _ => None,
    }
}

impl Demuxer {
    /// Open a TS stream. `cancel` aborts a blocked open or read (returns an error / EOF).
    ///
    /// Errors: the stream isn't MPEG-TS, or no program info arrived within the probe
    /// limits (twice).
    pub fn open<R: Read + Send + 'static>(
        reader: R,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        crate::init();
        // The reader moves into FFmpeg. To retry a failed probe over the same bytes, it
        // is shared, and what the first attempt consumed is recorded and replayed.
        let shared = Arc::new(std::sync::Mutex::new(Some(Replay {
            inner: reader,
            record: Some(Vec::new()),
            replay: Vec::new(),
            pos: 0,
        })));
        let mut last_err = None;
        for (attempt, (probesize, analyze)) in PROBE.iter().enumerate() {
            let src = SharedReader(shared.clone());
            let mut opts = ff::Dictionary::new();
            opts.set("probesize", &probesize.to_string());
            opts.set("analyzeduration", &analyze.to_string());
            opts.set("fpsprobesize", "0");
            let io = ff::format::context::StreamIo::from_read_with_capacity(src, 65_536)?;
            let c = cancel.clone();
            match ff::format::input_from_stream_with_interrupt(
                io,
                Some("stream.ts"),
                Some(opts),
                move || c.load(Ordering::Relaxed),
            ) {
                Ok(input) => {
                    let mut d = Self {
                        input,
                        video: None,
                        tracks: Vec::new(),
                        selected: None,
                        unwrap: Vec::new(),
                        nb_streams: 0,
                        tracks_changed: false,
                    };
                    d.scan_streams();
                    if d.video.is_none() && attempt + 1 < PROBE.len() {
                        last_err = Some(Error::NoVideo);
                        drop(d);
                        rewind(&shared);
                        continue;
                    }
                    if d.video.is_none() {
                        return Err(Error::NoVideo);
                    }
                    if let Some(r) = shared.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                        r.record = None; // stop recording: no retry after a good open
                    }
                    return Ok(d);
                }
                Err(e) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(e.into());
                    }
                    log::info!("stream probe {} failed: {e}", attempt + 1);
                    last_err = Some(e.into());
                    rewind(&shared);
                }
            }
        }
        Err(last_err.unwrap_or(Error::NoVideo))
    }

    /// Open a seekable TS source (the rewind ring, a recording). One probe: the reader
    /// is moved into FFmpeg, so a failed open cannot be retried over the same bytes.
    /// `wake` is raised for a seek; it aborts a blocked read only once `armed` is set,
    /// which the caller does after this returns, so the probe itself is not cancelled
    /// by a seek that arrives while the stream is opening.
    pub fn open_seekable<R: Read + Seek + Send + 'static>(
        reader: R,
        cancel: Arc<AtomicBool>,
        wake: Arc<AtomicBool>,
        armed: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        crate::init();
        let io = ff::format::context::StreamIo::from_read_seek_with_capacity(reader, 65_536)?;
        let mut opts = ff::Dictionary::new();
        // The retry budget of [`Demuxer::open`], in one pass.
        opts.set("probesize", "2000000");
        opts.set("analyzeduration", "2000000");
        opts.set("fpsprobesize", "0");
        let input = ff::format::input_from_stream_with_interrupt(
            io,
            Some("stream.ts"),
            Some(opts),
            move || {
                cancel.load(Ordering::Relaxed)
                    || (armed.load(Ordering::Relaxed) && wake.load(Ordering::Relaxed))
            },
        )?;
        let mut d = Self {
            input,
            video: None,
            tracks: Vec::new(),
            selected: None,
            unwrap: Vec::new(),
            nb_streams: 0,
            tracks_changed: false,
        };
        d.scan_streams();
        if d.video.is_none() {
            return Err(Error::NoVideo);
        }
        Ok(d)
    }

    /// Seek to a byte offset. The index already picked a keyframe; MPEG-TS then
    /// resyncs on the next 0x47. PTS unwrap restarts so the jump is not a 33-bit wrap.
    pub fn seek_byte(&mut self, pos: u64) -> Result<(), Error> {
        self.input.clear_interrupt();
        self.input.clear_eof();
        // AVSEEK_FLAG_BYTE. A timestamp seek on a growing custom-I/O TS has no
        // index to land on. If the demuxer refuses the flag, move the I/O and
        // drop its buffered packet anyway: the next read starts at `pos`.
        const AVSEEK_FLAG_BYTE: i32 = 2;
        let pos = i64::try_from(pos).unwrap_or(i64::MAX);
        let ctx = unsafe { self.input.as_mut_ptr() };
        let ret = unsafe { ffi::avformat_seek_file(ctx, -1, pos, pos, pos, AVSEEK_FLAG_BYTE) };
        if ret < 0 {
            self.input.clear_interrupt();
            self.input.clear_eof();
            let io = unsafe {
                let pb = (*ctx).pb;
                if pb.is_null() {
                    return Err(ff::Error::from(ret).into());
                }
                ffi::avio_seek(pb, pos, 0)
            };
            if io < 0 {
                return Err(ff::Error::from(io as i32).into());
            }
            let flushed = unsafe { ffi::avformat_flush(ctx) };
            if flushed < 0 {
                return Err(ff::Error::from(flushed).into());
            }
        }
        // A seek to the end of a growing file can set EOF on the way there. The next
        // read has to block for new bytes, not end the broadcast.
        self.input.clear_eof();
        for u in &mut self.unwrap {
            *u = PtsUnwrap::default();
        }
        Ok(())
    }

    /// Re-read the streams (at open, and when the PMT adds streams later).
    fn scan_streams(&mut self) {
        let n = self.input.nb_streams() as usize;
        self.unwrap.resize(n, PtsUnwrap::default());
        let prev_lang = self
            .selected
            .and_then(|i| self.tracks.get(i))
            .map(|t| t.stream);
        self.tracks.clear();
        self.video = None;
        for s in self.input.streams() {
            let p = s.parameters();
            let disp = s.disposition();
            if self.video.is_none()
                && let Some(c) = codec_of(p.id())
            {
                self.video = Some((s.index(), c));
            } else if let Some(name) = audio_name(p.id()) {
                let ch = unsafe { (*p.as_ptr()).ch_layout.nb_channels } as u16;
                self.tracks.push(Track {
                    stream: s.index(),
                    language: s
                        .metadata()
                        .get("language")
                        .filter(|l| !l.is_empty() && *l != "und")
                        .map(str::to_string),
                    visual_impaired: disp
                        .contains(ff::format::stream::Disposition::VISUAL_IMPAIRED),
                    hearing_impaired: disp
                        .contains(ff::format::stream::Disposition::HEARING_IMPAIRED),
                    codec: name.to_string(),
                    channels: ch,
                });
            }
        }
        self.selected = prev_lang
            .and_then(|s| self.tracks.iter().position(|t| t.stream == s))
            .or(if self.tracks.is_empty() {
                None
            } else {
                Some(0)
            });
        self.nb_streams = n;
        self.apply_discard();
    }

    fn apply_discard(&mut self) {
        let keep_video = self.video.map(|(i, _)| i);
        let keep_audio = self
            .selected
            .and_then(|t| self.tracks.get(t))
            .map(|t| t.stream);
        unsafe {
            let ctx = self.input.as_mut_ptr();
            for i in 0..(*ctx).nb_streams as usize {
                let st = *(*ctx).streams.add(i);
                (*st).discard = if Some(i) == keep_video || Some(i) == keep_audio {
                    ffi::AVDiscard::AVDISCARD_DEFAULT
                } else {
                    ffi::AVDiscard::AVDISCARD_ALL
                };
            }
        }
    }

    /// The video codec and its parameters.
    pub fn video(&self) -> Option<(Codec, ff::codec::Parameters)> {
        let (i, c) = self.video?;
        Some((c, self.input.stream(i)?.parameters()))
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// The audio track playing (index into [`Demuxer::tracks`]).
    pub fn selected_track(&self) -> Option<usize> {
        self.selected
    }

    /// Codec parameters of a track, for its decoder.
    pub fn track_parameters(&self, track: usize) -> Option<ff::codec::Parameters> {
        let t = self.tracks.get(track)?;
        Some(self.input.stream(t.stream)?.parameters())
    }

    /// Switch the audio track. Returns false for an unknown index.
    pub fn select_track(&mut self, track: usize) -> bool {
        if track >= self.tracks.len() {
            return false;
        }
        self.selected = Some(track);
        self.apply_discard();
        true
    }

    /// True once after the stream list changed (a PMT update added streams).
    pub fn take_tracks_changed(&mut self) -> bool {
        std::mem::take(&mut self.tracks_changed)
    }

    /// The next packet of the video or the chosen audio track. `Ok(None)` at the end of
    /// the stream (or after a cancel).
    pub fn read(&mut self) -> Result<Option<DemuxPacket>, Error> {
        loop {
            let mut pkt = ff::Packet::empty();
            match pkt.read(&mut self.input) {
                Ok(()) => {}
                Err(ff::Error::Eof) | Err(ff::Error::Exit) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            if self.input.nb_streams() as usize != self.nb_streams {
                let before = self.tracks.clone();
                self.scan_streams();
                if self.tracks != before {
                    self.tracks_changed = true;
                }
            }
            let idx = pkt.stream();
            let kind = if self.video.is_some_and(|(v, _)| v == idx) {
                PacketKind::Video
            } else if let Some(t) = self
                .selected
                .filter(|t| self.tracks.get(*t).is_some_and(|x| x.stream == idx))
            {
                PacketKind::Audio(t)
            } else {
                continue;
            };
            let tb = self
                .input
                .stream(idx)
                .map(|s| s.time_base())
                .unwrap_or(ff::Rational(1, 90_000));
            let u = &mut self.unwrap[idx];
            let fix = |v: i64, u: &mut PtsUnwrap| -> i64 {
                let ticks = if tb == ff::Rational(1, 90_000) {
                    v
                } else {
                    (i128::from(v) * i128::from(tb.numerator()) * 90_000
                        / i128::from(tb.denominator().max(1))) as i64
                };
                u.unwrap(ticks)
            };
            let pts = pkt.pts().map(|p| fix(p, u));
            let dts = pkt.dts().map(|d| {
                // dts shares the pts's unwrap offset (it's never 2^32 ticks away).
                match pts {
                    Some(p) => p + (d - pkt.pts().unwrap_or(d)),
                    None => fix(d, u),
                }
            });
            pkt.set_pts(pts);
            pkt.set_dts(dts);
            return Ok(Some(DemuxPacket { kind, packet: pkt }));
        }
    }
}

fn rewind<R>(shared: &Arc<std::sync::Mutex<Option<Replay<R>>>>) {
    if let Some(r) = shared.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        // Everything consumed so far = the old replay buffer, then what was newly read.
        let rec = r.record.take().unwrap_or_default();
        r.replay.extend_from_slice(&rec);
        r.pos = 0;
        r.record = Some(Vec::new());
    }
}

/// Lets the reader outlive one failed `StreamIo` (shared through a mutex; only one
/// context reads at a time).
struct SharedReader<R>(Arc<std::sync::Mutex<Option<Replay<R>>>>);

impl<R: Read> Read for SharedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.0.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            Some(r) => r.read(buf),
            None => Ok(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_across_the_33_bit_wrap() {
        let mut u = PtsUnwrap::default();
        let near = WRAP - 3003;
        assert_eq!(u.unwrap(near), near);
        assert_eq!(u.unwrap(near + 1500), near + 1500);
        // Wrapped: small again, continues upward.
        assert_eq!(u.unwrap(500), WRAP + 500);
        assert_eq!(u.unwrap(3500), WRAP + 3500);
        // A late packet from before the wrap still maps below it.
        assert_eq!(u.unwrap(WRAP - 100), WRAP - 100);
    }

    #[test]
    fn replay_rewinds_to_the_start() {
        let mut r = Replay {
            inner: &b"abcdef"[..],
            record: Some(Vec::new()),
            replay: Vec::new(),
            pos: 0,
        };
        let mut b = [0u8; 4];
        assert_eq!(r.read(&mut b).unwrap(), 4);
        let shared = Arc::new(std::sync::Mutex::new(Some(r)));
        rewind(&shared);
        let mut all = Vec::new();
        SharedReader(shared).read_to_end(&mut all).unwrap();
        assert_eq!(all, b"abcdef");
    }
}
