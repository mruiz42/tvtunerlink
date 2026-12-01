//! `fake-tuner`: run the fake HDHomeRun for demos and the GUI end-to-end checks.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use fake_tuner::FakeTuner;

const HELP: &str = "\
fake-tuner: a fake HDHomeRun tuner for tvtunerlink's tests (never a real device)

USAGE:
    fake-tuner serve [OPTIONS]

SERVE OPTIONS:
    --clips <DIR>            Generated clips (ci/make-test-clips.sh) [default: none, null packets]
    --api <ADDR>             JSON API address [default: 127.0.0.1:0]
    --stream <ADDR>          Stream address [default: 127.0.0.1:0]
    --port-file <FILE>       Write {\"api\":<port>,\"stream\":<port>} here once listening
    --no-signal-delay <S>    Seconds before channel 8.1 answers 807 [default: 10]
    --stall-after <S>        Seconds channel 9.1 sends before stalling [default: 3]
    --scan-secs <S>          Length of a simulated scan [default: 10]
    --fail-favorites         Answer 500 to favorite changes
    --upgrade-available      Report a firmware upgrade in discover.json
";

fn secs(v: &str) -> Result<Duration, String> {
    v.parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
        .ok_or_else(|| format!("not a number of seconds: {v}"))
}

fn addr(v: &str) -> Result<SocketAddr, String> {
    v.parse().map_err(|_| format!("not an address: {v}"))
}

fn serve(args: &[String]) -> Result<(), String> {
    let mut b = FakeTuner::builder();
    let mut port_file: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().ok_or(format!("{a} needs a value"));
        b = match a.as_str() {
            "--clips" => b.clips(val()?),
            "--api" => b.api_addr(addr(&val()?)?),
            "--stream" => b.stream_addr(addr(&val()?)?),
            "--port-file" => {
                port_file = Some(PathBuf::from(val()?));
                b
            }
            "--no-signal-delay" => b.no_signal_delay(secs(&val()?)?),
            "--stall-after" => b.stall_after(secs(&val()?)?),
            "--scan-secs" => b.scan_duration(secs(&val()?)?),
            "--fail-favorites" => b.fail_favorites(true),
            "--upgrade-available" => b.upgrade_available(true),
            other => return Err(format!("unknown option {other} (see --help)")),
        };
    }
    let h = b.start().map_err(|e| format!("can't listen: {e}"))?;
    let ports = format!(
        "{{\"api\":{},\"stream\":{}}}",
        h.api.port(),
        h.stream.port()
    );
    if let Some(f) = &port_file {
        // Write then rename, so a script polling for the file never reads half of it.
        let tmp = f.with_extension("tmp");
        std::fs::write(&tmp, &ports).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, f).map_err(|e| e.to_string())?;
    }
    eprintln!(
        "fake-tuner: API http://{} stream http://{}  ({ports})",
        h.api, h.stream
    );
    loop {
        std::thread::park();
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("serve") => serve(&args[1..]),
        Some("-h" | "--help") | None => {
            print!("{HELP}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other} (see --help)")),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fake-tuner: {e}");
            ExitCode::FAILURE
        }
    }
}
