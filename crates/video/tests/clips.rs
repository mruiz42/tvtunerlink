//! Decode, deinterlace, downmix and track tests on the generated clips
//! (`ci/make-test-clips.sh`). They skip visibly when the clips are missing, unless
//! `TVTUNERLINK_REQUIRE_CLIPS=1`.

mod common;

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::{Paced, clip, decode, open_file, tone};
use video::{Codec, Demuxer, HwMode, VideoPipeline};

fn pts_strictly_increasing(frames: &[video::Frame]) -> bool {
    frames
        .windows(2)
        .all(|w| w[0].pts_us.unwrap() < w[1].pts_us.unwrap())
}

#[test]
fn mpeg2_1080i_doubles_to_progressive_field_rate_in_order() {
    let Some(p) = clip("mpeg2_1080i_ac3_51.ts") else {
        return;
    };
    let d = decode(open_file(&p), None, HwMode::Auto);
    let n = d.frames.len();
    // ~600 interlaced pictures in → ~1200 frames out (field rate).
    assert!(
        n as f64 >= d.video_packets as f64 * 1.9,
        "{n} out for {} in",
        d.video_packets
    );
    assert!(d.frames.iter().all(|f| (f.width, f.height) == (1920, 1080)));
    assert!(d.frames.iter().all(|f| f.deinterlaced));
    // B-frame order: output timestamps never go back (the LOW_DELAY bug would break this).
    assert!(pts_strictly_increasing(&d.frames));
    let span = d.frames[n - 1].pts_us.unwrap() - d.frames[0].pts_us.unwrap();
    let fps = (n - 1) as f64 / (span as f64 / 1e6);
    assert!((fps - 59.94).abs() < 0.5, "fps {fps}");
}

#[test]
fn h264_720p_passes_through_undoubled() {
    let Some(p) = clip("h264_720p_ac3.ts") else {
        return;
    };
    let d = decode(open_file(&p), None, HwMode::Auto);
    let n = d.frames.len();
    assert!(
        n as f64 <= d.video_packets as f64 * 1.05,
        "{n} out for {} in",
        d.video_packets
    );
    assert!(n as f64 >= d.video_packets as f64 * 0.9);
    assert!(d.frames.iter().all(|f| !f.deinterlaced));
    assert!(pts_strictly_increasing(&d.frames));
}

#[test]
fn sd_480i_keeps_its_sample_aspect_ratio() {
    let Some(p) = clip("mpeg2_480i_ac3_20.ts") else {
        return;
    };
    let d = decode(open_file(&p), None, HwMode::Off);
    assert!(!d.frames.is_empty());
    assert!(d.frames.iter().all(|f| f.sar == (32, 27) && f.width == 720));
    assert!((d.frames[0].display_aspect() - 16.0 / 9.0).abs() < 0.01);
    assert!(d.frames.iter().all(|f| !f.hw));
}

#[test]
fn ac3_51_downmixes_to_stereo_with_the_centre_in_both() {
    let Some(p) = clip("mpeg2_1080i_ac3_51.ts") else {
        return;
    };
    let d = decode(open_file(&p), Some(0), HwMode::Off);
    let pcm = &d.pcm;
    assert!(!pcm.is_empty());
    assert!(pcm.iter().all(|p| p.channels == 2 && p.rate == 48_000));
    let all: Vec<f32> = pcm
        .iter()
        .skip(10)
        .take(200)
        .flat_map(|p| p.samples.clone())
        .collect();
    let (l1k, r1k) = (
        tone(&all, 0, 48_000.0, 1000.0),
        tone(&all, 1, 48_000.0, 1000.0),
    );
    let (l300, r300) = (
        tone(&all, 0, 48_000.0, 300.0),
        tone(&all, 1, 48_000.0, 300.0),
    );
    eprintln!("centre 1 kHz L {l1k:.4} R {r1k:.4}; front-left 300 Hz L {l300:.4} R {r300:.4}");
    // The centre (1 kHz) lands equally in both sides, about 3 dB under the front left.
    assert!(l1k > 0.02 && (l1k / r1k - 1.0).abs() < 0.1);
    let db = 20.0 * (l1k / l300).log10();
    assert!((-6.0..=0.0).contains(&db), "centre vs front {db:.1} dB");
    // Front left stays left.
    assert!(l300 > 10.0 * r300);
}

#[test]
fn lists_tracks_with_language_and_described_video() {
    let Some(p) = clip("mpeg2_1080i_ac3_51.ts") else {
        return;
    };
    let d = Demuxer::open(open_file(&p), Arc::new(AtomicBool::new(false))).unwrap();
    let t = d.tracks();
    assert_eq!(t.len(), 3);
    let langs: Vec<_> = t.iter().map(|t| t.language.as_deref()).collect();
    assert_eq!(langs, [Some("eng"), Some("spa"), Some("eng")]);
    assert_eq!(
        t.iter().map(|t| t.visual_impaired).collect::<Vec<_>>(),
        [false, false, true]
    );
    assert_eq!(t[0].channels, 6);
    assert_eq!(t[0].codec, "AC-3");
    assert_eq!(d.video().unwrap().0, Codec::Mpeg2);
}

/// Flips one byte in about 1 % of TS packets (seeded), like a weak signal.
struct Corrupt<R> {
    inner: R,
    seed: u64,
}

impl<R: Read> Read for Corrupt<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        for pkt in buf[..n].chunks_mut(188) {
            self.seed = self
                .seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            if (self.seed >> 33).is_multiple_of(100) && pkt.len() > 20 {
                let at = 4 + ((self.seed >> 40) as usize % (pkt.len() - 4));
                pkt[at] ^= 0x5a;
            }
        }
        Ok(n)
    }
}

#[test]
fn a_weak_signal_keeps_decoding() {
    let Some(p) = clip("mpeg2_480i_ac3_20.ts") else {
        return;
    };
    let clean = decode(open_file(&p), None, HwMode::Off).frames.len();
    let bad = decode(
        Corrupt {
            inner: open_file(&p),
            seed: 42,
        },
        None,
        HwMode::Off,
    )
    .frames
    .len();
    eprintln!("clean {clean} frames, corrupted {bad}");
    assert!(bad as f64 > clean as f64 * 0.8);
}

#[test]
fn opening_a_live_paced_stream_is_quick() {
    let Some(p) = clip("mpeg2_1080i_ac3_51.ts") else {
        return;
    };
    let rate = std::fs::metadata(&p).unwrap().len() as f64 / 20.0;
    let t = Instant::now();
    let d = Demuxer::open(
        Paced::new(open_file(&p), rate),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let took = t.elapsed();
    eprintln!("open took {took:?}");
    assert!(took < Duration::from_millis(700), "{took:?}");
    assert_eq!(d.tracks().len(), 3);
}

#[test]
fn hardware_that_isnt_there_falls_back_to_software() {
    let Some(p) = clip("mpeg2_480i_ac3_20.ts") else {
        return;
    };
    use video::ff::ffi::AVHWDeviceType::*;
    // A backend this machine can't open (VA-API on macOS/Windows, CUDA on most Linux CI).
    let absent = if cfg!(target_os = "linux") {
        (AV_HWDEVICE_TYPE_CUDA, "NVDEC")
    } else {
        (AV_HWDEVICE_TYPE_VAAPI, "VA-API")
    };
    let mut d = Demuxer::open(open_file(&p), Arc::new(AtomicBool::new(false))).unwrap();
    let (codec, params) = d.video().unwrap();
    let mut v = VideoPipeline::with_candidates(codec, Some(params), &[absent], true).unwrap();
    let mut frames = 0;
    while let Some(pkt) = d.read().unwrap() {
        if pkt.kind == video::PacketKind::Video {
            frames += v.push(&pkt.packet).unwrap().len();
        }
        if frames > 30 {
            break;
        }
    }
    assert!(frames > 30, "{frames}");
    if v.hw_backend().is_some() {
        eprintln!("note: {} opened here; fallback not exercised", absent.1);
    }
}

/// Feed packets of `p` into `v`; returns (packets fed, frames out).
fn feed(d: &mut Demuxer, v: &mut VideoPipeline, packets: usize) -> (usize, usize) {
    let (mut n, mut frames) = (0, 0);
    while n < packets {
        let Some(pkt) = d.read().unwrap() else { break };
        if pkt.kind == video::PacketKind::Video {
            n += 1;
            frames += v.push(&pkt.packet).unwrap().len();
        }
    }
    (n, frames)
}

fn mpeg2_pipeline(p: &std::path::Path) -> (Demuxer, VideoPipeline) {
    let d = Demuxer::open(
        std::fs::File::open(p).unwrap(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let (codec, params) = d.video().unwrap();
    let v = VideoPipeline::new(codec, Some(params), HwMode::Off, true).unwrap();
    (d, v)
}

/// M2: hardware that starts failing *after* pictures came out is replaced by software
/// after HW_GIVE_UP_LATER failed packets in a row, and the picture continues.
#[test]
fn hardware_failing_mid_stream_falls_back_and_the_picture_continues() {
    let Some(p) = clip("mpeg2_480i_ac3_20.ts") else {
        return;
    };
    let (mut d, mut v) = mpeg2_pipeline(&p);
    let (_, before) = feed(&mut d, &mut v, 90);
    assert!(before > 100, "{before}");
    v.inject_hw_failures_for_test(video::decoder::HW_GIVE_UP_LATER);
    let (_, during) = feed(&mut d, &mut v, video::decoder::HW_GIVE_UP_LATER as usize);
    assert!(v.fell_back_to_software());
    assert!(v.hw_backend().is_none());
    // Software resumes at the next keyframe (GOP 30): pictures within ~1 s of packets.
    let (_, after) = feed(&mut d, &mut v, 60);
    eprintln!("frames before {before}, during the failure {during}, after the switch {after}");
    assert!(after >= 40, "picture didn't continue: {after}");
}

/// …and before the first picture, after HW_GIVE_UP_AT_START.
#[test]
fn hardware_failing_from_the_start_falls_back() {
    let Some(p) = clip("mpeg2_480i_ac3_20.ts") else {
        return;
    };
    let (mut d, mut v) = mpeg2_pipeline(&p);
    v.inject_hw_failures_for_test(video::decoder::HW_GIVE_UP_AT_START);
    feed(&mut d, &mut v, video::decoder::HW_GIVE_UP_AT_START as usize);
    assert!(v.fell_back_to_software());
    let (_, frames) = feed(&mut d, &mut v, 90);
    assert!(frames >= 60, "{frames}");
}

/// A weak signal (failures with pictures in between) never gives hardware up.
#[test]
fn scattered_errors_dont_trigger_the_fallback() {
    let Some(p) = clip("mpeg2_480i_ac3_20.ts") else {
        return;
    };
    let (mut d, mut v) = mpeg2_pipeline(&p);
    feed(&mut d, &mut v, 60);
    // 5 rounds of 99 packets: stays inside the 599-picture clip.
    for _ in 0..5 {
        // Just under the limit in a row, then pictures again.
        v.inject_hw_failures_for_test(video::decoder::HW_GIVE_UP_LATER - 1);
        feed(
            &mut d,
            &mut v,
            video::decoder::HW_GIVE_UP_LATER as usize - 1,
        );
        let (_, f) = feed(&mut d, &mut v, 40);
        assert!(f > 0);
    }
    assert!(!v.fell_back_to_software());
}
