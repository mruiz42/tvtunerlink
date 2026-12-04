//! The recording index on real broadcast-like clips (see ci/make-test-clips.sh).

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use tvtunerlink_core::FileIndex;

/// `None` (skip) when the clip isn't made; a failure with `TVTUNERLINK_REQUIRE_CLIPS`.
fn clip(name: &str) -> Option<PathBuf> {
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

fn check(name: &str) {
    let Some(path) = clip(name) else { return };
    let ix = FileIndex::build(&path, &AtomicBool::new(false)).unwrap();
    // 20 s clips with a keyframe about every second: the last one is in the final second.
    let d = ix.duration();
    assert!(
        d >= Duration::from_secs(18) && d <= Duration::from_secs(20),
        "{name}: {d:?}"
    );
    assert!(ix.keys().len() >= 15, "{name}: {} keys", ix.keys().len());
    assert!(
        ix.keys()
            .windows(2)
            .all(|w| w[0].offset < w[1].offset && w[0].pts_us < w[1].pts_us)
    );
    // Every key is on a packet boundary the demuxer can open at.
    assert!(ix.keys().iter().all(|k| k.offset % 188 == 0), "{name}");
    let mid = ix.key_at(Duration::from_secs(10)).unwrap();
    let t = ix.time_at(mid.offset);
    assert!(
        t <= Duration::from_secs(10) && t > Duration::from_secs(8),
        "{name}: {t:?}"
    );
}

#[test]
fn mpeg2_1080i_is_indexed_end_to_end() {
    check("mpeg2_1080i_ac3_51.ts");
}

#[test]
fn h264_is_indexed_end_to_end() {
    check("h264_720p_ac3.ts");
}

#[test]
fn the_pts_rollover_does_not_cut_the_recording_short() {
    check("wrap_480i.ts");
}

#[test]
fn restarting_timestamps_still_add_up() {
    // Two 10 s halves whose timestamps both start at zero: 20 s, where reading the
    // timestamps alone (as ffprobe does) says 10.
    let Some(path) = clip("discont_layout.ts") else {
        return;
    };
    let ix = FileIndex::build(&path, &AtomicBool::new(false)).unwrap();
    let d = ix.duration();
    assert!(
        d >= Duration::from_secs(19) && d <= Duration::from_secs(22),
        "{d:?}"
    );
}
