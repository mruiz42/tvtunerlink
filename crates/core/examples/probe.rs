//! READ-ONLY live probe of a tuner: GET requests only. Prints the model, the lineup size
//! and codec mix, and the tuners' state. Device IDs, DeviceAuth and IP addresses are
//! never printed, so the output can be pasted into notes.
//!
//!     cargo run -p tvtunerlink-core --example probe -- <tuner-ip[:port]>

use std::collections::BTreeMap;
use std::process::ExitCode;

use tvtunerlink_core::Device;

fn main() -> ExitCode {
    let Some(host) = std::env::args().nth(1) else {
        eprintln!("usage: probe <tuner-ip[:port]>");
        return ExitCode::FAILURE;
    };
    match run(&host) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(host: &str) -> Result<(), tvtunerlink_core::Error> {
    let (dev, d) = Device::connect(host)?;
    println!(
        "model {}  firmware {} {}  tuners {}  upgrade available: {}",
        d.model_number.as_deref().unwrap_or("?"),
        d.firmware_name.as_deref().unwrap_or("?"),
        d.firmware_version.as_deref().unwrap_or("?"),
        d.tuner_count.map(|n| n.to_string()).unwrap_or("?".into()),
        if d.upgrade_available.is_some() {
            "yes"
        } else {
            "no"
        },
    );
    let lineup = dev.lineup()?;
    let mut mix: BTreeMap<String, usize> = BTreeMap::new();
    for c in &lineup {
        let key = format!(
            "{}+{}{}",
            c.video_codec.as_deref().unwrap_or("-"),
            c.audio_codec.as_deref().unwrap_or("-"),
            if c.is_hd() { " HD" } else { "" }
        );
        *mix.entry(key).or_default() += 1;
    }
    println!(
        "{} channels ({} favorites, {} DRM)",
        lineup.len(),
        lineup.iter().filter(|c| c.is_favorite()).count(),
        lineup.iter().filter(|c| c.is_drm()).count()
    );
    for (k, n) in mix {
        println!("  {n:>4}  {k}");
    }
    let ls = dev.lineup_status()?;
    println!(
        "scan in progress: {}  source: {}  sources: {}",
        ls.scanning(),
        ls.source.as_deref().unwrap_or("?"),
        ls.source_list.join(", ")
    );
    for t in dev.status()? {
        match t.what() {
            Some(what) => println!(
                "  {:<7} {what}  signal {}%  quality {}%",
                t.resource,
                t.signal_strength_percent.unwrap_or(0),
                t.signal_quality_percent.unwrap_or(0)
            ),
            None => println!("  {:<7} idle", t.resource),
        }
    }
    Ok(())
}
