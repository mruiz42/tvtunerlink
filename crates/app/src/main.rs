//! tvtunerlink: watch live TV from an HDHomeRun tuner (unofficial; not affiliated with
//! SiliconDust).

mod app;
mod audio;
mod channels;
mod connect;
mod dvr;
mod icons;
mod ingest;
mod jobs;
mod logfile;
mod paths;
mod playback;
mod render;
mod scan;
mod settings;
mod state;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use eframe::egui;
use video::HwMode;

const HELP: &str = "\
tvtunerlink: watch live TV from an HDHomeRun tuner (unofficial)

USAGE:
    tvtunerlink [OPTIONS]

OPTIONS:
    --host <ADDR>            Tuner address (IP, host:port); skips the connect screen
    --channel <N>            Play this channel right away (e.g. 7.1)
    --audio-track <N>        Start on this audio track (0-based)
    --hw <auto|off>          Hardware video decoding [default: the setting, auto]
    --fresh                  Start from default settings and don't save any
    --screenshot <PATH>      Save a PPM screenshot (plus PATH.json with the player's
                             state) after --screenshot-after seconds, then exit
    --screenshot-after <S>   [default: 5]
    -h, --help               This help

Keys: ↑/↓ change channel, Enter plays the selection, digits + Enter tune a number,
Backspace returns to the previous channel, Space pause, ←/→ seek 10 seconds,
M mute, +/- volume, A audio track, F fullscreen, S stop, Ctrl/⌘+F search.
";

pub struct Args {
    pub host: Option<String>,
    pub channel: Option<String>,
    pub audio_track: Option<usize>,
    pub hw: Option<HwMode>,
    pub fresh: bool,
    pub screenshot: Option<PathBuf>,
    pub screenshot_after: f32,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args> {
    let mut a = Args {
        host: None,
        channel: None,
        audio_track: None,
        hw: None,
        fresh: false,
        screenshot: None,
        screenshot_after: 5.0,
    };
    let mut it = args;
    while let Some(arg) = it.next() {
        let mut val = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--host" => {
                let h = val()?;
                device::Host::parse(&h).with_context(|| format!("bad --host {h}"))?;
                a.host = Some(h);
            }
            "--channel" => {
                let c = val()?;
                if !device::addr::valid_guide_number(&c) {
                    bail!("--channel must look like 7 or 7.1, got {c}");
                }
                a.channel = Some(c);
            }
            "--audio-track" => a.audio_track = Some(val()?.parse().context("--audio-track")?),
            "--hw" => {
                a.hw = Some(match val()?.as_str() {
                    "auto" => HwMode::Auto,
                    "off" => HwMode::Off,
                    s => bail!("--hw must be auto or off, got {s}"),
                })
            }
            "--fresh" => a.fresh = true,
            "--screenshot" => a.screenshot = Some(PathBuf::from(val()?)),
            "--screenshot-after" => {
                a.screenshot_after = val()?.parse().context("--screenshot-after")?
            }
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            s => bail!("unknown argument {s} (see --help)"),
        }
    }
    Ok(a)
}

/// Window / taskbar icon: 32×32 RGBA (see `assets/icon-32.rgba`), original for this project.
fn app_icon() -> egui::IconData {
    const RGBA: &[u8] = include_bytes!("../assets/icon-32.rgba");
    egui::IconData {
        rgba: RGBA.to_vec(),
        width: 32,
        height: 32,
    }
}

fn main() -> Result<()> {
    logfile::init();
    let args = parse_args(std::env::args().skip(1))?;
    // --fresh: settings live in a throwaway directory, so test runs never touch (or
    // depend on) what the user saved.
    let persistence_path = args.fresh.then(|| {
        std::env::temp_dir()
            .join(format!("tvtunerlink-fresh-{}", std::process::id()))
            .join("app.ron")
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("tvtunerlink")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0])
            .with_icon(app_icon()),
        renderer: eframe::Renderer::Wgpu,
        multisampling: 0,
        depth_buffer: 0,
        persistence_path,
        ..Default::default()
    };
    let screenshot = args.screenshot.clone().map(|path| app::Screenshot {
        path,
        at: Instant::now() + Duration::from_secs_f32(args.screenshot_after.max(0.0)),
        requested: false,
    });
    let result = eframe::run_native(
        "tvtunerlink",
        options,
        Box::new(move |cc| {
            let settings: settings::Settings = if args.fresh {
                settings::Settings::default()
            } else {
                cc.storage
                    .and_then(|s| eframe::get_value(s, settings::STORAGE_KEY))
                    .unwrap_or_default()
            };
            Ok(Box::new(app::App::new(cc, settings, args, screenshot)?))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"));
    // Into the log file too: started from the Dock there is no terminal to show it.
    match &result {
        Ok(()) => log::info!("tvtunerlink exited normally"),
        Err(e) => log::error!("tvtunerlink stopped with an error: {e:#}"),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &[&str]) -> Result<Args> {
        parse_args(s.iter().map(|s| s.to_string()))
    }

    #[test]
    fn arguments() {
        let a = parse(&["--host", "192.0.2.10:8080", "--channel", "7.1", "--fresh"]).unwrap();
        assert_eq!(a.host.as_deref(), Some("192.0.2.10:8080"));
        assert_eq!(a.channel.as_deref(), Some("7.1"));
        assert!(a.fresh);
        assert!(parse(&["--channel", "7.1&x"]).is_err());
        assert!(parse(&["--host", "a b"]).is_err());
        assert!(parse(&["--hw", "maybe"]).is_err());
        assert!(parse(&["--wat"]).is_err());
        assert!(parse(&["--host"]).is_err());
    }
}
