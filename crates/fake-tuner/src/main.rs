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
    fake-tuner check-shot <SHOT.json> [CHECKS]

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
    --fail-scan              Answer 503 to a scan start
    --scan-impossible        Report ScanPossible 0 and refuse scans

CHECK-SHOT (tvtunerlink --screenshot X.ppm writes X.json next to it):
    --expect <KEY=VALUE>     The JSON field equals VALUE (strings unquoted)
    --min <KEY=N>            The numeric JSON field is at least N
    --max <KEY=N>            The numeric JSON field is at most N
    --min-luma-std <N>       Luma standard deviation inside `video_rect` (from the
                             .ppm next to the JSON) is at least N (not black/uniform)
    --expect-any <KEY=A|B>   The JSON field equals one of the values
    --contains <KEY=VALUE>   The JSON array field contains VALUE
    --lacks <KEY=VALUE>      The JSON array field doesn't contain VALUE
    --expect-state <S>       Same as --expect state=S
    --expect-channels <N>    Same as --expect channels=N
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
            "--fail-scan" => b.fail_scan(true),
            "--scan-impossible" => b.scan_possible(false),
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

/// A JSON field rendered for comparison (strings without quotes).
fn field(v: &serde_json::Value, key: &str) -> Option<String> {
    let f = v.get(key)?;
    Some(match f {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

fn kv(s: &str) -> Result<(&str, &str), String> {
    s.split_once('=')
        .ok_or(format!("expected KEY=VALUE, got {s}"))
}

/// Luma standard deviation of the PPM inside `rect` = [x, y, w, h] (pixels).
fn luma_std(ppm: &[u8], rect: [f64; 4]) -> Result<f64, String> {
    // "P6\n<w> <h>\n255\n" then RGB.
    let mut fields = Vec::new();
    let mut pos = 0;
    while fields.len() < 4 {
        while pos < ppm.len() && ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let start = pos;
        while pos < ppm.len() && !ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        fields.push(String::from_utf8_lossy(&ppm[start..pos]).into_owned());
    }
    pos += 1;
    if fields[0] != "P6" {
        return Err("not a P6 PPM".into());
    }
    let w: usize = fields[1].parse().map_err(|_| "bad PPM width")?;
    let h: usize = fields[2].parse().map_err(|_| "bad PPM height")?;
    let px = &ppm[pos..];
    let x0 = (rect[0].max(0.0) as usize).min(w);
    let y0 = (rect[1].max(0.0) as usize).min(h);
    let x1 = ((rect[0] + rect[2]) as usize).min(w);
    let y1 = ((rect[1] + rect[3]) as usize).min(h);
    let (mut n, mut sum, mut sq) = (0f64, 0f64, 0f64);
    for y in (y0..y1).step_by(2) {
        for x in (x0..x1).step_by(2) {
            let i = (y * w + x) * 3;
            if i + 2 >= px.len() {
                continue;
            }
            let l = 0.2126 * f64::from(px[i])
                + 0.7152 * f64::from(px[i + 1])
                + 0.0722 * f64::from(px[i + 2]);
            n += 1.0;
            sum += l;
            sq += l * l;
        }
    }
    if n == 0.0 {
        return Err("empty video_rect".into());
    }
    let mean = sum / n;
    Ok((sq / n - mean * mean).max(0.0).sqrt())
}

fn check_shot(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("check-shot needs the JSON path")?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
    println!("{path}: {}", serde_json::to_string(&v).unwrap_or_default());
    let mut failures = Vec::new();
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        let val = it.next().ok_or(format!("{a} needs a value"))?;
        match a.as_str() {
            "--expect" | "--expect-state" | "--expect-channels" => {
                let (k, want) = match a.as_str() {
                    "--expect-state" => ("state", val.as_str()),
                    "--expect-channels" => ("channels", val.as_str()),
                    _ => kv(val)?,
                };
                let got = field(&v, k);
                if got.as_deref() != Some(want) {
                    failures.push(format!("{k}: expected {want}, got {got:?}"));
                }
            }
            "--expect-any" => {
                let (k, wants) = kv(val)?;
                let got = field(&v, k);
                if !wants.split('|').any(|w| got.as_deref() == Some(w)) {
                    failures.push(format!("{k}: expected one of {wants}, got {got:?}"));
                }
            }
            "--contains" | "--lacks" => {
                let (k, want) = kv(val)?;
                let has = v
                    .get(k)
                    .and_then(|x| x.as_array())
                    .is_some_and(|arr| arr.iter().any(|e| e.as_str() == Some(want)));
                if has != (a == "--contains") {
                    failures.push(format!(
                        "{k}: expected {} {want}",
                        if has { "no" } else { "a" }
                    ));
                }
            }
            "--min" | "--max" => {
                let (k, n) = kv(val)?;
                let n: f64 = n.parse().map_err(|_| format!("bad number in {val}"))?;
                match v.get(k).and_then(|x| x.as_f64()) {
                    Some(g) if (a == "--min" && g >= n) || (a == "--max" && g <= n) => {}
                    got => failures.push(format!("{k}: expected {} {n}, got {got:?}", &a[2..])),
                }
            }
            "--min-luma-std" => {
                let n: f64 = val.parse().map_err(|_| format!("bad number {val}"))?;
                let rect: Vec<f64> = v
                    .get("video_rect")
                    .and_then(|r| r.as_array())
                    .map(|r| r.iter().filter_map(|x| x.as_f64()).collect())
                    .unwrap_or_default();
                if rect.len() != 4 {
                    failures.push("no video_rect in the JSON".into());
                    continue;
                }
                let ppm_path = std::path::Path::new(path).with_extension("ppm");
                let ppm =
                    std::fs::read(&ppm_path).map_err(|e| format!("{}: {e}", ppm_path.display()))?;
                let sd = luma_std(&ppm, [rect[0], rect[1], rect[2], rect[3]])?;
                println!("luma std in video_rect: {sd:.1}");
                if sd < n {
                    failures.push(format!("luma std {sd:.1} < {n} (black or uniform picture)"));
                }
            }
            other => return Err(format!("unknown check {other}")),
        }
    }
    if failures.is_empty() {
        println!("check-shot: OK");
        Ok(())
    } else {
        Err(format!("check-shot FAILED:\n  {}", failures.join("\n  ")))
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("serve") => serve(&args[1..]),
        Some("check-shot") => check_shot(&args[1..]),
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
