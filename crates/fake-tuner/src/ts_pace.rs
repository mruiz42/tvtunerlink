//! Real-time pacing of an MPEG-TS clip by its PCR, so bytes arrive in the same bursts and
//! at the same rate as from a real tuner. Clips loop; a PCR jump (loop, wrap or splice)
//! is bridged with a small step instead of a pause.

use std::time::Duration;

pub const PACKET: usize = 188;
/// PCR runs at 27 MHz and wraps at 2^33 × 300.
const PCR_HZ: i64 = 27_000_000;
const PCR_WRAP: i64 = (1 << 33) * 300;
/// Step used to bridge a PCR discontinuity.
const BRIDGE: i64 = PCR_HZ / 25;

/// PCR (27 MHz units) and PID of a TS packet, if it carries one.
pub fn pcr_of(pkt: &[u8]) -> Option<(u16, i64)> {
    if pkt.len() < 12 || pkt[0] != 0x47 {
        return None;
    }
    let pid = (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2]);
    let afc = (pkt[3] >> 4) & 0x3;
    if afc & 0x2 == 0 || pkt[4] < 7 || pkt[5] & 0x10 == 0 {
        return None;
    }
    let b = &pkt[6..12];
    let base = (i64::from(b[0]) << 25)
        | (i64::from(b[1]) << 17)
        | (i64::from(b[2]) << 9)
        | (i64::from(b[3]) << 1)
        | (i64::from(b[4]) >> 7);
    let ext = (i64::from(b[4] & 1) << 8) | i64::from(b[5]);
    Some((pid, base * 300 + ext))
}

/// Turns a clip into (send-at offset, chunk) pairs, forever (looping).
pub struct Pacer<'a> {
    clip: &'a [u8],
    pos: usize,
    pcr_pid: Option<u16>,
    last_pcr: Option<i64>,
    /// Stream time of the last PCR, in 27 MHz units from the start.
    t: i64,
}

impl<'a> Pacer<'a> {
    /// `clip` must hold whole 188-byte packets (a trailing partial packet is ignored).
    pub fn new(clip: &'a [u8]) -> Self {
        Self {
            clip: &clip[..clip.len() - clip.len() % PACKET],
            pos: 0,
            pcr_pid: None,
            last_pcr: None,
            t: 0,
        }
    }

    /// The next chunk (the packets up to and including the next PCR packet) and when to
    /// send it, as an offset from the start of the stream. `None` for an empty clip.
    pub fn next_chunk(&mut self) -> Option<(Duration, &'a [u8])> {
        if self.clip.is_empty() {
            return None;
        }
        if self.pos >= self.clip.len() {
            self.pos = 0;
        }
        let start = self.pos;
        // At most ~0.5 s of a clip without PCRs per chunk, so it still flows.
        let limit = (start + 2000 * PACKET).min(self.clip.len());
        while self.pos < limit {
            let pkt = &self.clip[self.pos..self.pos + PACKET];
            self.pos += PACKET;
            if let Some((pid, pcr)) = pcr_of(pkt) {
                let pid_ok = *self.pcr_pid.get_or_insert(pid) == pid;
                if pid_ok {
                    self.advance(pcr);
                    break;
                }
            }
        }
        let at = Duration::from_nanos((self.t.max(0) as u64) * 1000 / 27);
        Some((at, &self.clip[start..self.pos]))
    }

    fn advance(&mut self, pcr: i64) {
        if let Some(prev) = self.last_pcr {
            let mut d = pcr - prev;
            if d < -PCR_WRAP / 2 {
                d += PCR_WRAP; // the 33-bit wrap
            }
            // Backwards or more than a second: a loop or splice. Bridge it.
            if !(0..=PCR_HZ).contains(&d) {
                d = BRIDGE;
            }
            self.t += d;
        }
        self.last_pcr = Some(pcr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcr_packet(pcr: i64) -> Vec<u8> {
        let (base, ext) = (pcr / 300, pcr % 300);
        let mut p = vec![0xFFu8; PACKET];
        p[..4].copy_from_slice(&[0x47, 0x01, 0x00, 0x20]);
        p[4] = 183;
        p[5] = 0x10;
        p[6] = (base >> 25) as u8;
        p[7] = (base >> 17) as u8;
        p[8] = (base >> 9) as u8;
        p[9] = (base >> 1) as u8;
        p[10] = (((base & 1) << 7) as u8) | 0x7e | ((ext >> 8) as u8);
        p[11] = ext as u8;
        p
    }

    fn null_packet() -> Vec<u8> {
        let mut p = vec![0xFFu8; PACKET];
        p[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        p
    }

    #[test]
    fn reads_pcr() {
        assert_eq!(pcr_of(&pcr_packet(123_456_789)), Some((0x100, 123_456_789)));
        assert_eq!(pcr_of(&null_packet()), None);
    }

    #[test]
    fn paces_by_pcr_and_bridges_jumps_and_the_wrap() {
        let mut clip = Vec::new();
        let near_wrap = PCR_WRAP - PCR_HZ / 10;
        for pcr in [near_wrap, near_wrap + PCR_HZ / 20, PCR_HZ / 20] {
            clip.extend(null_packet());
            clip.extend(pcr_packet(pcr));
        }
        let mut p = Pacer::new(&clip);
        let ts: Vec<Duration> = (0..4).map(|_| p.next_chunk().unwrap().0).collect();
        assert_eq!(ts[0], Duration::ZERO);
        assert_eq!(ts[1], Duration::from_millis(50));
        // Across the 2^33 wrap: 50 ms + 50 ms, no jump.
        assert_eq!(ts[2], Duration::from_millis(150));
        // Looping back to the first PCR: bridged with 40 ms.
        assert_eq!(ts[3], Duration::from_millis(190));
    }
}
