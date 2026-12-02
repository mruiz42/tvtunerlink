//! tvtunerlink-core against the in-repo fake tuner: every endpoint, the URL rewrite, the
//! stream error mapping, cancel and stall.

use std::io::Read;
use std::time::{Duration, Instant};

use fake_tuner::{EventKind, FakeTuner, Handle};
use tvtunerlink_core::{CancelToken, Device, Error, StreamOpts, TuneError, TunerStream};

fn fake() -> Handle {
    FakeTuner::builder()
        .no_signal_delay(Duration::from_millis(300))
        .stall_after(Duration::from_millis(500))
        .start()
        .expect("start fake tuner")
}

fn url(h: &Handle, ch: &str) -> String {
    format!("http://127.0.0.1:{}/auto/v{ch}", h.stream.port())
}

fn quick() -> StreamOpts {
    StreamOpts {
        stall_timeout: Duration::from_millis(700),
        ..StreamOpts::default()
    }
}

#[test]
fn every_endpoint_parses_and_urls_are_rewritten() {
    let h = fake();
    let (dev, d) = Device::connect(&h.api_host()).unwrap();
    assert_eq!(d.model_number.as_deref(), Some("HDFX-2US"));
    assert_eq!(d.tuner_count, Some(2));
    assert!(d.upgrade_available.is_none());

    let lineup = dev.lineup().unwrap();
    assert_eq!(lineup.len(), 9);
    // The fake lists 192.0.2.10:<stream port>; we must get our host, same port.
    assert_eq!(lineup[0].url, url(&h, "1.1"));
    let bare = lineup.iter().find(|c| c.guide_number == "9.1").unwrap();
    assert!(bare.video_codec.is_none() && !bare.is_hd());
    assert!(
        lineup
            .iter()
            .find(|c| c.guide_number == "10.1")
            .unwrap()
            .is_drm()
    );

    let st = dev.status().unwrap();
    assert_eq!(st.len(), 2);
    assert!(st.iter().all(|t| !t.busy()));
    let ls = dev.lineup_status().unwrap();
    assert!(!ls.scanning());
    assert_eq!(ls.source_list, ["Antenna", "Cable"]);
}

#[test]
fn connect_errors_are_distinct() {
    // Nothing listening on this port (bound then dropped).
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let e = Device::connect(&format!("127.0.0.1:{port}")).unwrap_err();
    assert!(matches!(e, Error::Unreachable { .. }), "{e}");

    // Something answers, but it isn't a tuner: the fake's stream port 404s the API path.
    let h = fake();
    let e = Device::connect(&format!("127.0.0.1:{}", h.stream.port())).unwrap_err();
    assert!(matches!(e, Error::NotATuner { .. }), "{e}");

    assert!(matches!(Device::connect("not a host"), Err(Error::Addr(_))));
}

#[test]
fn favorites_round_trip_and_validation() {
    let h = fake();
    let (dev, _) = Device::connect(&h.api_host()).unwrap();
    dev.set_favorite("1.1", true).unwrap();
    assert_eq!(h.is_favorite("1.1"), Some(true));
    // The raw `+` reached the fake as the tuner's own page sends it.
    assert!(h.events().iter().any(|e| matches!(&e.kind,
        EventKind::Request { query, .. } if query == "favorite=+1.1")));
    assert!(dev.lineup().unwrap()[0].is_favorite());
    dev.set_favorite("1.1", false).unwrap();
    assert_eq!(h.is_favorite("1.1"), Some(false));

    assert!(matches!(
        dev.set_favorite("1.1&scan=start", true),
        Err(Error::InvalidGuideNumber(_))
    ));
    h.set_fail_favorites(true);
    assert!(matches!(
        dev.set_favorite("2.1", false),
        Err(Error::Status { status: 500, .. })
    ));
}

#[test]
fn streams_and_error_mapping() {
    let h = fake();
    let no = CancelToken::new();
    let mut a = TunerStream::open(&url(&h, "1.1"), &quick(), &no).unwrap();
    assert_eq!(a.resource(), Some("tuner0"));
    let mut buf = [0u8; 188];
    a.read_exact(&mut buf).unwrap();
    assert_eq!(buf[0], 0x47);
    let _b = TunerStream::open(&url(&h, "2.1"), &quick(), &no).unwrap();

    // Both tuners in use: 805, at once.
    let t = Instant::now();
    let e = TunerStream::open(&url(&h, "3.1"), &quick(), &no)
        .err()
        .unwrap();
    assert_eq!(e, TuneError::AllTunersBusy);
    assert!(
        t.elapsed() < Duration::from_millis(100),
        "{:?}",
        t.elapsed()
    );
    drop((a, _b));

    let wait_free = || {
        let t = Instant::now();
        while h.active_streams() > 0 && t.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait_free();
    let t = Instant::now();
    let e = TunerStream::open(&url(&h, "8.1"), &quick(), &no)
        .err()
        .unwrap();
    assert_eq!(e, TuneError::NoSignal);
    assert!(t.elapsed() >= Duration::from_millis(300));

    let e = TunerStream::open(&url(&h, "10.1"), &quick(), &no)
        .err()
        .unwrap();
    assert_eq!(e, TuneError::ContentProtected);
    let e = TunerStream::open(&url(&h, "77.7"), &quick(), &no)
        .err()
        .unwrap();
    assert_eq!(e, TuneError::UnknownChannel);

    wait_free();
    h.start_scan();
    let e = TunerStream::open(&url(&h, "1.1"), &quick(), &no)
        .err()
        .unwrap();
    assert_eq!(e, TuneError::DeviceBusy);
}

#[test]
fn cancel_frees_the_tuner_quickly_even_while_waiting() {
    let h = fake();
    let tok = CancelToken::new();
    let s = TunerStream::open(&url(&h, "1.1"), &quick(), &tok).unwrap();
    let t = Instant::now();
    tok.cancel();
    let closed = loop {
        if let Some(e) = h
            .events()
            .into_iter()
            .find(|e| matches!(e.kind, EventKind::StreamClose { .. }))
        {
            break e.at;
        }
        assert!(t.elapsed() < Duration::from_secs(1), "never closed");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(closed - t < Duration::from_millis(100), "{:?}", closed - t);
    drop(s);

    // Cancel while the tuner is still deciding (the slow no-signal answer).
    let slow = FakeTuner::builder()
        .no_signal_delay(Duration::from_secs(10))
        .start()
        .unwrap();
    let tok = CancelToken::new();
    let t2 = tok.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        t2.cancel();
    });
    let t = Instant::now();
    let e = TunerStream::open(&url(&slow, "8.1"), &quick(), &tok)
        .err()
        .unwrap();
    assert_eq!(e, TuneError::Cancelled);
    assert!(
        t.elapsed() < Duration::from_millis(600),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn a_stall_times_out() {
    let h = fake();
    let no = CancelToken::new();
    let mut s = TunerStream::open(&url(&h, "9.1"), &quick(), &no).unwrap();
    let mut buf = vec![0u8; 65536];
    let t = Instant::now();
    let err = loop {
        match s.read(&mut buf) {
            Ok(0) => panic!("unexpected end"),
            Ok(_) => {}
            Err(e) => break e,
        }
        assert!(t.elapsed() < Duration::from_secs(5));
    };
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    // Sent for 0.5 s, then nothing for the 0.7 s stall timeout.
    assert!(
        t.elapsed() >= Duration::from_millis(1100),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn a_scan_runs_reports_progress_and_replaces_the_lineup() {
    let h = FakeTuner::builder()
        .scan_duration(Duration::from_millis(600))
        .start()
        .unwrap();
    let (dev, _) = Device::connect(&h.api_host()).unwrap();
    assert!(
        dev.lineup()
            .unwrap()
            .iter()
            .any(|c| c.guide_number == "6.1")
    );
    // A stream running when the scan starts is cut.
    let mut s = TunerStream::open(&url(&h, "1.1"), &quick(), &CancelToken::new()).unwrap();
    dev.scan_start("Antenna").unwrap();
    // The exact request the tuner's own page sends.
    assert!(
        h.events().iter().any(|e| matches!(&e.kind,
        EventKind::Request { method, path, query }
            if method == "POST" && path == "/lineup.post" && query == "scan=start&source=Antenna"))
    );
    let mut buf = vec![0u8; 65536];
    let cut = (0..50).any(|_| matches!(s.read(&mut buf), Ok(0) | Err(_)));
    assert!(cut, "the scan should cut running streams");
    let ls = dev.lineup_status().unwrap();
    assert!(ls.scanning());
    assert!(ls.progress.is_some() && ls.source.is_none());
    std::thread::sleep(Duration::from_millis(700));
    let ls = dev.lineup_status().unwrap();
    assert!(!ls.scanning());
    let lineup = dev.lineup().unwrap();
    assert!(lineup.iter().any(|c| c.guide_number == "11.1"));
    assert!(!lineup.iter().any(|c| c.guide_number == "6.1"));
}

#[test]
fn a_scan_can_be_stopped_and_bad_requests_are_refused() {
    let h = FakeTuner::builder()
        .scan_duration(Duration::from_secs(30))
        .start()
        .unwrap();
    let (dev, _) = Device::connect(&h.api_host()).unwrap();
    // Checked before anything is sent.
    for bad in ["", "Antenna&scan=abort", "Ante nna", "../x"] {
        assert!(
            matches!(dev.scan_start(bad), Err(Error::InvalidSource(_))),
            "{bad:?}"
        );
    }
    assert!(
        !h.events()
            .iter()
            .any(|e| matches!(&e.kind, EventKind::Request { method, .. } if method == "POST"))
    );
    dev.scan_start("Cable").unwrap();
    assert!(dev.lineup_status().unwrap().scanning());
    dev.scan_abort().unwrap();
    assert!(h.events().iter().any(|e| matches!(&e.kind,
        EventKind::Request { query, .. } if query == "scan=abort")));
    assert!(!dev.lineup_status().unwrap().scanning());
    // Aborted: the lineup is unchanged.
    assert_eq!(dev.lineup().unwrap().len(), 9);

    let refusing = FakeTuner::builder().fail_scan(true).start().unwrap();
    let (dev, _) = Device::connect(&refusing.api_host()).unwrap();
    assert!(matches!(
        dev.scan_start("Antenna"),
        Err(Error::Status { status: 503, .. })
    ));
    let impossible = FakeTuner::builder().scan_possible(false).start().unwrap();
    let (dev, _) = Device::connect(&impossible.api_host()).unwrap();
    assert!(!device_scan_possible(&dev));
}

fn device_scan_possible(dev: &Device) -> bool {
    tvtunerlink_core::truthy(&dev.lineup_status().unwrap().scan_possible)
}
