//! Video keyframes in an MPEG-TS byte stream, as (byte offset, PTS) pairs.
//!
//! The rewind buffer feeds this as it writes, so a seek lands on a picture a flushed
//! decoder can open. A finished recording is indexed the same way once, and the
//! index is cached beside it, so a recording can be scrubbed by time.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// A random-access point. Seeks land on one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    /// Video PTS of the keyframe, µs, unwrapped across the 33-bit rollover.
    pub pts_us: i64,
    /// Byte offset where a demuxer should start reading to decode it.
    pub offset: u64,
}

/// Which elementary stream the video PID turned out to be. MPEG-2 slice start
/// codes overlap H.264 NAL types, so a stream is one or the other.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EsKind {
    Unknown,
    Mpeg2,
    H264,
}

/// The 33-bit PTS rolls over about every 26.5 hours.
const PTS_WRAP: i64 = 1 << 33;

/// Finds MPEG-2 I-pictures and H.264 IDRs in TS packets fed in order.
pub struct KeyIndexer {
    /// Video PID, learned from a PES stream id `0xE0`–`0xEF`.
    video_pid: Option<u16>,
    es_kind: EsKind,
    /// Last video PTS, µs. A keyframe borrows this, not an audio PTS.
    last_video_pts_us: Option<i64>,
    /// Raw 90 kHz value of the last PTS, and the ticks added for rollovers so far.
    last_raw_pts: Option<i64>,
    wraps: i64,
    /// Offset of the current video PES (its payload-unit-start packet).
    pes_offset: u64,
    /// Sequence header or H.264 SPS, if one was seen recently.
    header_offset: Option<u64>,
    /// Tail of the video elementary stream so a start code can span packets.
    video_tail: Vec<u8>,
    /// Offset of the packet that produced `video_tail`.
    video_tail_offset: u64,
    /// Bytes of a TS packet split across feeds. `scan_at` is the offset of `scan[0]`.
    scan: Vec<u8>,
    scan_at: u64,
    last_key: Option<u64>,
    found: Vec<Access>,
}

impl Default for KeyIndexer {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyIndexer {
    pub fn new() -> Self {
        Self {
            video_pid: None,
            es_kind: EsKind::Unknown,
            last_video_pts_us: None,
            last_raw_pts: None,
            wraps: 0,
            pes_offset: 0,
            header_offset: None,
            video_tail: Vec::new(),
            video_tail_offset: 0,
            scan: Vec::new(),
            scan_at: 0,
            last_key: None,
            found: Vec::new(),
        }
    }

    /// Scan `data`, which starts at byte `offset` of the stream. Returns the
    /// keyframes found in it, in order.
    pub fn feed(&mut self, data: &[u8], offset: u64) -> Vec<Access> {
        if self.scan.is_empty() {
            self.scan_at = offset;
        }
        self.scan.extend_from_slice(data);
        self.drain_packets();
        std::mem::take(&mut self.found)
    }

    /// Walk whole packets with a cursor and drop what was used once at the end:
    /// a file feeds a megabyte at a time, and shifting it per packet is quadratic.
    fn drain_packets(&mut self) {
        let scan = std::mem::take(&mut self.scan);
        let mut i = 0usize;
        loop {
            if i >= scan.len() {
                break;
            }
            if scan[i] != 0x47 {
                match scan[i..].iter().position(|b| *b == 0x47) {
                    Some(n) => {
                        i += n;
                        continue;
                    }
                    None => {
                        i = scan.len();
                        break;
                    }
                }
            }
            if scan.len() - i < 188 {
                break;
            }
            // A second sync byte confirms the alignment. Without it, wait for more
            // unless this is all we have of a single packet.
            if scan.len() - i >= 376 && scan[i + 188] != 0x47 {
                i += 1;
                continue;
            }
            let at = self.scan_at + i as u64;
            self.note_packet(&scan[i..i + 188], at);
            i += 188;
        }
        self.scan_at += i as u64;
        self.scan = scan;
        self.scan.drain(..i);
    }

    fn note_packet(&mut self, pkt: &[u8], offset: u64) {
        if pkt.len() < 4 || pkt[0] != 0x47 {
            return;
        }
        let pid = (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2]);
        let pusi = pkt[1] & 0x40 != 0;
        let afc = (pkt[3] >> 4) & 0b11;
        let mut off = 4usize;
        let mut random = false;
        if afc == 2 || afc == 3 {
            if pkt.len() < 5 {
                return;
            }
            let afl = pkt[4] as usize;
            if pkt.len() < 5 + afl {
                return;
            }
            if afl > 0 && pkt[5] & 0x40 != 0 {
                random = true;
            }
            off = 5 + afl;
        }
        if afc == 1 || afc == 3 {
            let payload = &pkt[off..];
            if pusi {
                if let Some((sid, pts, es)) = pes_es(payload)
                    && (0xE0..=0xEF).contains(&sid)
                {
                    if self.video_pid.is_none() {
                        self.video_pid = Some(pid);
                    }
                    if self.video_pid == Some(pid) {
                        self.pes_offset = offset;
                        if let Some(pts) = pts {
                            let pts = self.unwrap_pts(pts);
                            self.last_video_pts_us = Some(pts_to_us(pts));
                        }
                        self.feed_video(es, offset);
                    }
                }
            } else if self.video_pid == Some(pid) {
                self.feed_video(payload, offset);
            }
        }
        // The random-access bit is one signal. The elementary stream is the other,
        // and `feed_video` already recorded it. Either way the PTS is the video one.
        if random && self.video_pid == Some(pid) {
            self.push_key(self.access_at(offset));
        }
    }

    /// Keep the timeline increasing across the 33-bit rollover. A small step back
    /// (B-frame order, a splice) is left alone; only a drop of more than half the
    /// range counts as a wrap.
    fn unwrap_pts(&mut self, raw: i64) -> i64 {
        if let Some(prev) = self.last_raw_pts {
            if prev - raw > PTS_WRAP / 2 {
                self.wraps += PTS_WRAP;
            } else if raw - prev > PTS_WRAP / 2 && self.wraps > 0 {
                // A late packet from before the wrap.
                self.last_raw_pts = Some(raw);
                return raw + self.wraps - PTS_WRAP;
            }
        }
        self.last_raw_pts = Some(raw);
        raw + self.wraps
    }

    /// Where a seek should open so the demuxer sees a whole PES, including a
    /// sequence header that sits a few packets before the picture.
    fn access_at(&self, picture: u64) -> u64 {
        let mut at = if self.pes_offset <= picture {
            self.pes_offset
        } else {
            picture
        };
        if let Some(h) = self.header_offset
            && h <= picture
            && picture - h <= 8 * 1024
        {
            at = at.min(h);
        }
        at
    }

    /// Scan video elementary stream for an MPEG-2 I-picture or an H.264 IDR.
    fn feed_video(&mut self, es: &[u8], packet_offset: u64) {
        if es.is_empty() && self.video_tail.is_empty() {
            return;
        }
        let mut buf = std::mem::take(&mut self.video_tail);
        let tail_len = buf.len();
        let tail_offset = self.video_tail_offset;
        buf.extend_from_slice(es);
        let mut i = 0;
        while i + 3 < buf.len() {
            if buf[i] != 0 || buf[i + 1] != 0 || buf[i + 2] != 1 {
                i += 1;
                continue;
            }
            let marker = buf[i + 3];
            let offset = if i < tail_len {
                tail_offset
            } else {
                packet_offset
            };
            if marker == 0x00 && self.es_kind != EsKind::H264 {
                // MPEG-2 picture header: need the coding type two bytes later.
                if i + 5 >= buf.len() {
                    break;
                }
                let coding = (buf[i + 5] >> 3) & 0x07;
                if matches!(coding, 1..=3) {
                    self.es_kind = EsKind::Mpeg2;
                    if coding == 1 {
                        self.push_key(self.access_at(offset));
                    }
                }
                i += 4;
                continue;
            }
            if matches!(marker, 0xB3 | 0xB8) && self.es_kind != EsKind::H264 {
                self.es_kind = EsKind::Mpeg2;
                self.header_offset = Some(offset);
                i += 4;
                continue;
            }
            // H.264: forbidden bit clear. SPS (7) is a header; IDR (5) is the picture.
            // Skipped once the stream is MPEG-2, whose slice start codes share those bits.
            if self.es_kind != EsKind::Mpeg2 && marker & 0x80 == 0 {
                let nal = marker & 0x1f;
                if nal == 7 {
                    self.es_kind = EsKind::H264;
                    self.header_offset = Some(offset);
                } else if nal == 5 {
                    self.es_kind = EsKind::H264;
                    self.push_key(self.access_at(offset));
                }
            }
            i += 3;
        }
        let keep_from = if i < buf.len() {
            i
        } else {
            buf.len().saturating_sub(8)
        };
        self.video_tail_offset = if keep_from < tail_len {
            tail_offset
        } else {
            packet_offset
        };
        self.video_tail = buf[keep_from..].to_vec();
    }

    fn push_key(&mut self, offset: u64) {
        let Some(pts_us) = self.last_video_pts_us else {
            return;
        };
        if self.last_key == Some(offset) {
            return;
        }
        self.last_key = Some(offset);
        self.found.push(Access { pts_us, offset });
    }
}

pub(crate) fn pts_to_us(pts90: i64) -> i64 {
    pts90.saturating_mul(1_000_000) / 90_000
}

/// PES stream id, PTS in 90 kHz ticks, and the elementary stream that follows the header.
fn pes_es(payload: &[u8]) -> Option<(u8, Option<i64>, &[u8])> {
    if payload.len() < 6 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
        return None;
    }
    let sid = payload[3];
    // Video, audio, and private_stream_1 carry the optional PES header.
    let has_ext = (0xC0..=0xEF).contains(&sid) || sid == 0xBD;
    if !has_ext || payload.len() < 9 {
        return Some((sid, None, &[]));
    }
    let es_off = 9 + payload[8] as usize;
    if payload.len() < es_off {
        return Some((sid, None, &[]));
    }
    Some((sid, pes_pts(payload), &payload[es_off..]))
}

/// PTS from a PES header, in 90 kHz ticks. `None` when this payload isn't a PES with a PTS.
fn pes_pts(payload: &[u8]) -> Option<i64> {
    if payload.len() < 14 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
        return None;
    }
    if payload[7] & 0x80 == 0 {
        return None;
    }
    let p = &payload[9..14];
    Some(
        ((i64::from(p[0]) & 0x0e) << 29)
            | (i64::from(p[1]) << 22)
            | ((i64::from(p[2]) & 0xfe) << 14)
            | (i64::from(p[3]) << 7)
            | ((i64::from(p[4]) & 0xfe) >> 1),
    )
}

/// Magic at the start of a cached `.idx` file. The last byte is the format version.
const IDX_MAGIC: &[u8; 8] = b"TVTLIDX2";

/// A jump in PTS bigger than this between keyframes, or any step back, is a
/// discontinuity (the tuner restarted, the station spliced): the timeline carries on.
const MAX_KEY_GAP_US: i64 = 10_000_000;
/// The step assumed across a discontinuity, at most: about one GOP.
const SPLICE_STEP_US: i64 = 2_000_000;

/// The keyframes of a whole recording: its length in time, and where to seek for a
/// point in it. Time runs on without gaps across PTS discontinuities, so a recording
/// with a splice still scrubs from start to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIndex {
    keys: Vec<Access>,
    /// Time of each key from the start of the recording, µs, continuous.
    times: Vec<i64>,
    /// Index of the first key of each stretch of continuous PTS.
    runs: Vec<usize>,
    /// Size of the file the index was built from. A different size means stale.
    len: u64,
}

impl FileIndex {
    /// Read the whole file once. `cancel` stops early with an `Interrupted` error.
    pub fn build(path: &Path, cancel: &AtomicBool) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut r = BufReader::with_capacity(1 << 20, file);
        let mut ix = KeyIndexer::new();
        let mut keys = Vec::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut at = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            keys.extend(ix.feed(&buf[..n], at));
            at += n as u64;
        }
        Ok(Self::from_keys(keys, len))
    }

    /// Keys in file order (a key at or before the previous offset is dropped).
    /// Recording time is the PTS step between keys, except across a discontinuity,
    /// where it advances by the last normal step.
    pub fn from_keys(keys: Vec<Access>, len: u64) -> Self {
        let mut out: Vec<Access> = Vec::with_capacity(keys.len());
        let mut times = Vec::with_capacity(keys.len());
        let mut runs = Vec::new();
        let mut step = 1_000_000i64;
        for k in keys {
            let Some(prev) = out.last() else {
                out.push(k);
                times.push(0);
                runs.push(0);
                continue;
            };
            if k.offset <= prev.offset {
                continue;
            }
            let d = k.pts_us - prev.pts_us;
            let t = times.last().copied().unwrap_or(0);
            if d > 0 && d <= MAX_KEY_GAP_US {
                step = d.min(SPLICE_STEP_US);
                times.push(t + d);
            } else {
                runs.push(out.len());
                times.push(t + step);
            }
            out.push(k);
        }
        Self {
            keys: out,
            times,
            runs,
            len,
        }
    }

    pub fn keys(&self) -> &[Access] {
        &self.keys
    }

    pub fn file_len(&self) -> u64 {
        self.len
    }

    /// From the first keyframe to the last. Zero with fewer than two.
    pub fn duration(&self) -> Duration {
        Duration::from_micros(self.times.last().copied().unwrap_or(0).max(0) as u64)
    }

    /// Index of the keyframe at or before `at` into the recording, so the picture
    /// after a seek is never past where the user pointed. Clamps to the first and last.
    pub fn key_index_at(&self, at: Duration) -> Option<usize> {
        if self.keys.is_empty() {
            return None;
        }
        let target = at.as_micros().min(i64::MAX as u128) as i64;
        Some(
            self.times
                .partition_point(|t| *t <= target)
                .saturating_sub(1),
        )
    }

    pub fn key_at(&self, at: Duration) -> Option<Access> {
        self.key_index_at(at).map(|i| self.keys[i])
    }

    /// Time into the recording of the keyframe at or before byte `offset`.
    pub fn time_at(&self, offset: u64) -> Duration {
        if self.keys.is_empty() {
            return Duration::ZERO;
        }
        let i = self.keys.partition_point(|k| k.offset <= offset);
        Duration::from_micros(self.times[i.saturating_sub(1)].max(0) as u64)
    }

    /// Where playback is, from the picture clock (raw PTS, µs). `anchor` is the key
    /// playback started or last seeked from; it follows playback into the next
    /// stretch when the clock jumps at a discontinuity. `None` when the clock fits
    /// neither (a stale picture right after a seek).
    pub fn position(&self, anchor: &mut usize, clock_us: i64) -> Option<Duration> {
        let a = (*anchor).min(self.keys.len().checked_sub(1)?);
        let run = self.runs.partition_point(|r| *r <= a).saturating_sub(1);
        let run_end = self.runs.get(run + 1).copied().unwrap_or(self.keys.len());
        let span = self.keys[run_end - 1].pts_us - self.keys[a].pts_us;
        let d = clock_us - self.keys[a].pts_us;
        let slack = 1_000_000 + SPLICE_STEP_US;
        if d >= -slack && d <= span + slack {
            *anchor = a;
            return Some(self.at_us(self.times[a] + d.max(0)));
        }
        // Into the next stretch: the clock jumped at the discontinuity.
        let next = *self.runs.get(run + 1)?;
        let d = clock_us - self.keys[next].pts_us;
        if d >= -slack && d <= MAX_KEY_GAP_US {
            *anchor = next;
            return Some(self.at_us(self.times[next] + d.max(0)));
        }
        None
    }

    fn at_us(&self, us: i64) -> Duration {
        Duration::from_micros(us.max(0) as u64).min(self.duration())
    }

    /// Write the index beside its recording.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut out = Vec::with_capacity(16 + self.keys.len() * 16);
        out.extend_from_slice(IDX_MAGIC);
        out.extend_from_slice(&self.len.to_le_bytes());
        for k in &self.keys {
            out.extend_from_slice(&k.offset.to_le_bytes());
            out.extend_from_slice(&k.pts_us.to_le_bytes());
        }
        let tmp = path.with_extension("idx.tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(&out)?;
        f.sync_all()?;
        std::fs::rename(tmp, path)
    }

    /// A cached index, if it is there, well-formed, and built from a file of
    /// `expect_len` bytes.
    pub fn load(path: &Path, expect_len: u64) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        if data.len() < 16 || &data[..8] != IDX_MAGIC || (data.len() - 16) % 16 != 0 {
            return None;
        }
        let len = u64::from_le_bytes(data[8..16].try_into().ok()?);
        if len != expect_len {
            return None;
        }
        // The length check above makes the trailing partial row empty.
        let (rows, _) = data[16..].as_chunks::<16>();
        let keys = rows
            .iter()
            .map(|c| Access {
                offset: u64::from_le_bytes(c[..8].try_into().expect("8 bytes")),
                pts_us: i64::from_le_bytes(c[8..].try_into().expect("8 bytes")),
            })
            .collect();
        Some(Self::from_keys(keys, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(offset: u64, secs: i64) -> Access {
        Access {
            offset,
            pts_us: 1_000_000 + secs * 1_000_000,
        }
    }

    #[test]
    fn a_seek_lands_on_the_key_at_or_before() {
        let ix = FileIndex::from_keys(vec![key(0, 0), key(100, 2), key(250, 4)], 300);
        assert_eq!(ix.duration(), Duration::from_secs(4));
        assert_eq!(ix.key_at(Duration::ZERO).unwrap().offset, 0);
        assert_eq!(ix.key_at(Duration::from_millis(3_900)).unwrap().offset, 100);
        assert_eq!(ix.key_at(Duration::from_secs(4)).unwrap().offset, 250);
        assert_eq!(ix.key_at(Duration::from_secs(99)).unwrap().offset, 250);
        assert_eq!(ix.time_at(120), Duration::from_secs(2));
        assert_eq!(ix.time_at(0), Duration::ZERO);
    }

    #[test]
    fn a_discontinuity_keeps_the_timeline_going() {
        // Keys a second apart, then the PTS restarts (the clip looped, a splice).
        let k = |offset, secs: f64| Access {
            offset,
            pts_us: (secs * 1e6) as i64,
        };
        let ix = FileIndex::from_keys(
            vec![
                k(0, 100.0),
                k(100, 101.0),
                k(200, 102.0),
                k(300, 5.0),
                k(400, 6.0),
                k(450, 6.0),
                k(440, 7.0),
            ],
            500,
        );
        assert_eq!(ix.keys().len(), 6, "the offset going back is dropped");
        assert_eq!(ix.duration(), Duration::from_secs(5));
        assert_eq!(ix.time_at(300), Duration::from_secs(3));
        assert_eq!(ix.key_at(Duration::from_millis(3_500)).unwrap().offset, 300);
        // Playing from the start: the clock is the first stretch's PTS...
        let mut anchor = 0;
        assert_eq!(
            ix.position(&mut anchor, 101_500_000),
            Some(Duration::from_millis(1_500))
        );
        // ...then it jumps back to 5 s at the splice: that's 3 s in.
        assert_eq!(
            ix.position(&mut anchor, 5_200_000),
            Some(Duration::from_millis(3_200))
        );
        assert_eq!(anchor, 3);
        // A seek into the second stretch anchors there directly.
        let mut anchor = ix.key_index_at(Duration::from_secs(4)).unwrap();
        assert_eq!(
            ix.position(&mut anchor, 6_000_000),
            Some(Duration::from_secs(4))
        );
        assert_eq!(ix.position(&mut anchor, 900_000_000), None);
    }

    #[test]
    fn pts_rollover_keeps_counting_up() {
        let mut ix = KeyIndexer::new();
        let near_end = PTS_WRAP - 90_000;
        assert_eq!(ix.unwrap_pts(near_end), near_end);
        // One second later, past the 33-bit rollover.
        assert_eq!(ix.unwrap_pts(0), PTS_WRAP);
        assert_eq!(ix.unwrap_pts(90_000), PTS_WRAP + 90_000);
        // B-frames step back a little: not a wrap.
        assert_eq!(ix.unwrap_pts(80_000), PTS_WRAP + 80_000);
    }

    #[test]
    fn the_cache_round_trips_and_goes_stale_with_the_file() {
        let dir = std::env::temp_dir().join(format!("tsindex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1.idx");
        let ix = FileIndex::from_keys(vec![key(0, 0), key(188 * 40, 2)], 188 * 100);
        ix.save(&path).unwrap();
        assert_eq!(FileIndex::load(&path, 188 * 100), Some(ix));
        assert_eq!(FileIndex::load(&path, 188 * 101), None, "the file grew");
        std::fs::write(&path, b"junk").unwrap();
        assert_eq!(FileIndex::load(&path, 188 * 100), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
