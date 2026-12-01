//! hdhr - a tiny HDHomeRun client that lets you just type the IP.

use clap::Parser;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

const COMMANDS: &[&str] = &["list", "play", "info", "m3u"];

#[derive(Parser)]
#[command(
    name = "hdhr",
    about = "HDHomeRun client - connect by IP.",
    after_help = "Usage:
  hdhr [IP]                 interactive channel picker (default)
  hdhr [IP] list            print the channel lineup
  hdhr [IP] play CHANNEL    play a channel by number (e.g. 7.1) or name
  hdhr [IP] info            device info + tuner status
  hdhr [IP] m3u [FILE]      write an .m3u playlist (stdout if no FILE)

The IP is remembered in ~/.config/hdhr/config.json after the first
successful connection, so you can omit it afterwards."
)]
struct Args {
    /// [IP] [list | play CHANNEL | info | m3u [FILE]]
    rest: Vec<String>,
    /// Video player to use
    #[arg(long, value_parser = ["mpv", "vlc", "iina", "ffplay"])]
    player: Option<String>,
    /// EXTEND models only: heavy, mobile, internet720, ...
    #[arg(long, value_name = "PROFILE")]
    transcode: Option<String>,
    /// Interactive mode: don't wait for the player to close
    #[arg(long)]
    background: bool,
}

type Result<T> = std::result::Result<T, String>;

// ------------------------------------------------------------------ config

#[derive(Serialize, Deserialize, Default)]
struct Config {
    host: Option<String>,
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("hdhr").join("config.json")
}

fn load_config() -> Config {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_config(cfg: &Config) {
    let p = config_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, serde_json::to_string_pretty(cfg).unwrap());
}

// ------------------------------------------------------------------ device API

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Discover {
    friendly_name: Option<String>,
    model_number: Option<String>,
    firmware_version: Option<String>,
    #[serde(rename = "DeviceID")]
    device_id: Option<String>,
    tuner_count: Option<u32>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(rename_all = "PascalCase", default)]
struct Channel {
    guide_number: String,
    guide_name: String,
    video_codec: Option<String>,
    #[serde(rename = "HD")]
    hd: Value,
    #[serde(rename = "DRM")]
    drm: Value,
    favorite: Value,
    #[serde(rename = "URL")]
    url: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Tuner {
    resource: String,
    vct_number: Option<String>,
    vct_name: Option<String>,
    frequency: Option<u64>,
    signal_strength_percent: Option<u32>,
    signal_quality_percent: Option<u32>,
    #[serde(rename = "TargetIP")]
    target_ip: Option<String>,
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty() && s != "0",
        _ => false,
    }
}

struct Device {
    /// Bare host the user typed (no port), used to rewrite stream URLs.
    host: String,
    /// http://host[:port]
    base: String,
    agent: ureq::Agent,
}

/// Split "host:port" / "[v6]:port" / "host" into (host, Some(port)).
fn split_host_port(netloc: &str) -> (&str, Option<&str>) {
    if let Some(rest) = netloc.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &netloc[..end + 2];
            let port = rest[end + 1..].strip_prefix(':');
            return (host, port);
        }
    }
    match netloc.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h, Some(p)),
        _ => (netloc, None),
    }
}

impl Device {
    fn new(input: &str) -> Device {
        let s = input.trim();
        let s = s.split_once("://").map(|(_, r)| r).unwrap_or(s);
        let netloc = s.split('/').next().unwrap_or(s).to_string();
        let (host, _) = split_host_port(&netloc);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        Device { host: host.to_string(), base: format!("http://{netloc}"), agent }
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}{}", self.base, path);
        let mut resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| format!("could not reach {url}: {e}"))?;
        resp.body_mut()
            .read_json::<T>()
            .map_err(|_| format!("{url} did not return the expected JSON - is this an HDHomeRun?"))
    }

    fn discover(&self) -> Result<Discover> {
        self.get("/discover.json")
    }

    fn status(&self) -> Result<Vec<Tuner>> {
        self.get("/status.json")
    }

    fn lineup(&self) -> Result<Vec<Channel>> {
        let mut chans: Vec<Channel> = self.get("/lineup.json")?;
        for c in &mut chans {
            c.url = self.fix_url(&c.url);
        }
        Ok(chans)
    }

    /// The lineup's stream URLs point at the device's own LAN IP. Rewrite them to the
    /// host the user typed, so it works over VPN / NAT / port-forwarding.
    fn fix_url(&self, url: &str) -> String {
        let Some((scheme, rest)) = url.split_once("://") else { return url.to_string() };
        let (netloc, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let port = split_host_port(netloc).1.map(|p| format!(":{p}")).unwrap_or_default();
        format!("{scheme}://{}{port}{path}", self.host)
    }
}

// ------------------------------------------------------------------ playback

fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn mac_app(name: &str) -> Option<PathBuf> {
    let p = match name {
        "vlc" => "/Applications/VLC.app/Contents/MacOS/VLC",
        "iina" => "/Applications/IINA.app/Contents/MacOS/iina-cli",
        "mpv" => "/Applications/mpv.app/Contents/MacOS/mpv",
        _ => return None,
    };
    Path::new(p).exists().then(|| PathBuf::from(p))
}

fn find_player(preferred: Option<&str>) -> Result<(&'static str, PathBuf)> {
    let all: [&'static str; 4] = ["mpv", "vlc", "iina", "ffplay"];
    for name in all {
        if preferred.is_some_and(|p| p != name) {
            continue;
        }
        if let Some(exe) = which(name).or_else(|| mac_app(name)) {
            return Ok((name, exe));
        }
    }
    Err(match preferred {
        Some(p) => format!("player {p:?} not found"),
        None => "no video player found. Install one, e.g. `brew install mpv` or `sudo apt install mpv`.".into(),
    })
}

fn player_args(name: &str, url: &str, title: &str) -> Vec<String> {
    match name {
        // Joining a live MPEG-2 stream mid-GOP makes the decoder spam warnings until the
        // next sequence header; hide those. Captions start off (press `j` to cycle them).
        "mpv" => vec![
            format!("--force-media-title={title}"),
            "--cache=yes".into(),
            "--msg-level=ffmpeg=fatal".into(),
            "--sid=no".into(),
            url.into(),
        ],
        "vlc" => vec![format!("--meta-title={title}"), "--quiet".into(), url.into()],
        "ffplay" => vec![
            "-window_title".into(), title.into(), "-autoexit".into(),
            "-loglevel".into(), "error".into(), url.into(),
        ],
        _ => vec![url.into()],
    }
}

struct IgnoreSigint;

impl IgnoreSigint {
    fn new() -> Self {
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
        IgnoreSigint
    }
}

impl Drop for IgnoreSigint {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }
}

fn play(chan: &Channel, args: &Args, wait: bool) -> Result<()> {
    let mut url = chan.url.clone();
    if let Some(t) = &args.transcode {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("transcode=");
        url.push_str(t);
    }
    let title = format!("{} {}", chan.guide_number, chan.guide_name).trim().to_string();
    let (name, exe) = find_player(args.player.as_deref())?;
    println!("▶ {title}  ({url}) via {name}");
    let mut cmd = Command::new(&exe);
    cmd.args(player_args(name, &url, &title));
    if wait {
        // Ctrl+C should stop the player, not hdhr: ignore SIGINT while the player runs
        // (the child still gets it from the terminal), then restore the default.
        let _guard = IgnoreSigint::new();
        cmd.status().map_err(|e| format!("failed to run {}: {e}", exe.display()))?;
    } else {
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        cmd.spawn().map_err(|e| format!("failed to run {}: {e}", exe.display()))?;
    }
    Ok(())
}

// ------------------------------------------------------------------ formatting

fn fmt_chan(c: &Channel) -> String {
    let mut tags = Vec::new();
    if truthy(&c.hd) {
        tags.push("HD".to_string());
    }
    if truthy(&c.drm) {
        tags.push("DRM".to_string());
    }
    if truthy(&c.favorite) {
        tags.push("★".to_string());
    }
    if let Some(codec) = &c.video_codec {
        tags.push(codec.clone());
    }
    format!("{:>7}  {:<20} {}", c.guide_number, c.guide_name, tags.join(" "))
}

fn find_channel<'a>(chans: &'a [Channel], query: &str) -> Option<&'a Channel> {
    let q = query.trim().to_lowercase();
    chans
        .iter()
        .find(|c| c.guide_number.to_lowercase() == q)
        .or_else(|| chans.iter().find(|c| c.guide_name.to_lowercase() == q))
        .or_else(|| {
            let partial: Vec<_> = chans.iter().filter(|c| c.guide_name.to_lowercase().contains(&q)).collect();
            (partial.len() == 1).then(|| partial[0])
        })
}

fn filter_chans(chans: &[Channel], q: &str) -> Vec<Channel> {
    let q = q.to_lowercase();
    chans
        .iter()
        .filter(|c| c.guide_number.to_lowercase().contains(&q) || c.guide_name.to_lowercase().contains(&q))
        .cloned()
        .collect()
}

fn or_q(o: &Option<String>) -> &str {
    o.as_deref().unwrap_or("?")
}

// ------------------------------------------------------------------ commands

fn cmd_info(dev: &Device) -> Result<()> {
    let d = dev.discover()?;
    println!(
        "{}  {}",
        d.friendly_name.as_deref().unwrap_or("HDHomeRun"),
        d.model_number.as_deref().unwrap_or("")
    );
    println!("  Device ID : {}", or_q(&d.device_id));
    println!("  Firmware  : {}", or_q(&d.firmware_version));
    println!("  Tuners    : {}", d.tuner_count.map(|n| n.to_string()).unwrap_or("?".into()));
    println!("  Address   : {}", dev.base);
    let Ok(status) = dev.status() else { return Ok(()) };
    println!("\nTuners:");
    for t in status {
        if t.vct_number.is_some() || t.frequency.is_some_and(|f| f > 0) {
            let mut what = format!(
                "{} {}",
                t.vct_number.as_deref().unwrap_or(""),
                t.vct_name.as_deref().unwrap_or("")
            )
            .trim()
            .to_string();
            if what.is_empty() {
                what = format!("{:.0} MHz", t.frequency.unwrap_or(0) as f64 / 1e6);
            }
            let pct = |v: Option<u32>| v.map(|n| n.to_string()).unwrap_or("?".into());
            println!(
                "  {:<8} {:<24} signal {}%  quality {}%  → {}",
                t.resource,
                what,
                pct(t.signal_strength_percent),
                pct(t.signal_quality_percent),
                t.target_ip.as_deref().unwrap_or("")
            );
        } else {
            println!("  {:<8} idle", t.resource);
        }
    }
    Ok(())
}

fn cmd_list(dev: &Device) -> Result<()> {
    for c in dev.lineup()? {
        println!("{}", fmt_chan(&c));
    }
    Ok(())
}

fn cmd_m3u(dev: &Device, out: Option<&str>) -> Result<()> {
    let mut text = String::from("#EXTM3U\n");
    for c in dev.lineup()? {
        text += &format!(
            "#EXTINF:-1 tvg-chno=\"{0}\",{0} {1}\n{2}\n",
            c.guide_number, c.guide_name, c.url
        );
    }
    match out {
        Some(path) => {
            std::fs::write(path, text).map_err(|e| format!("could not write {path}: {e}"))?;
            println!("wrote {path}");
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn cmd_play(dev: &Device, query: &str, args: &Args) -> Result<()> {
    let chans = dev.lineup()?;
    if let Some(c) = find_channel(&chans, query) {
        return play(c, args, true);
    }
    let matches = filter_chans(&chans, query);
    if matches.is_empty() {
        return Err(format!("no channel matching '{query}'"));
    }
    println!("'{query}' is ambiguous:");
    for m in &matches {
        println!("{}", fmt_chan(m));
    }
    Err("pick one of the channels above".into())
}

fn cmd_interactive(dev: &Device, d: &Discover, args: &Args) -> Result<()> {
    println!(
        "Connected to {} {} ({} tuners) at {}",
        d.friendly_name.as_deref().unwrap_or("HDHomeRun"),
        d.model_number.as_deref().unwrap_or(""),
        d.tuner_count.map(|n| n.to_string()).unwrap_or("?".into()),
        dev.base
    );
    let chans = dev.lineup()?;
    if chans.is_empty() {
        return Err(format!("lineup is empty - run a channel scan on the device first (http://{}/)", dev.host));
    }
    let help = "Type a channel number or name to play it, text to filter the list, \
                '' to show all, 'i' for tuner info, 'q' to quit.";
    println!("{help}");
    let wait = !args.background;
    let mut shown = chans.clone();
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        println!();
        for (i, c) in shown.iter().enumerate() {
            println!("{:>3}) {}", i + 1, fmt_chan(c));
        }
        print!("\nchannel> ");
        io::stdout().flush().ok();
        let Some(Ok(line)) = lines.next() else {
            println!();
            return Ok(());
        };
        let q = line.trim();
        let result = match q {
            "q" | "quit" | "exit" => return Ok(()),
            "?" | "h" | "help" => {
                println!("{help}");
                Ok(())
            }
            "i" => cmd_info(dev),
            "" => {
                shown = chans.clone();
                Ok(())
            }
            _ => {
                // A list index, unless it's also a real channel number like "7".
                let index = q.parse::<usize>().ok().filter(|n| (1..=shown.len()).contains(n));
                if let (Some(n), None) = (index, find_channel(&chans, q)) {
                    play(&shown[n - 1].clone(), args, wait)
                } else if let Some(c) = find_channel(&chans, q) {
                    play(c, args, wait)
                } else {
                    let matches = filter_chans(&chans, q);
                    match matches.len() {
                        0 => {
                            println!("no channel matching '{q}'");
                            Ok(())
                        }
                        1 => play(&matches[0], args, wait),
                        _ => {
                            shown = matches;
                            Ok(())
                        }
                    }
                }
            }
        };
        if let Err(e) = result {
            eprintln!("error: {e}");
        }
    }
}

// ------------------------------------------------------------------ main

fn run(args: Args) -> Result<()> {
    let mut rest = args.rest.clone();
    let mut cfg = load_config();
    let host = if rest.first().is_some_and(|s| !COMMANDS.contains(&s.as_str())) {
        rest.remove(0)
    } else if let Some(h) = cfg.host.clone() {
        h
    } else {
        print!("HDHomeRun IP address: ");
        io::stdout().flush().ok();
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
        let h = line.trim().to_string();
        if h.is_empty() {
            return Err("no IP given".into());
        }
        h
    };

    let dev = Device::new(&host);
    let discover = dev.discover()?; // fails clearly if unreachable; don't save a bad IP
    if cfg.host.as_deref() != Some(host.as_str()) {
        cfg.host = Some(host);
        save_config(&cfg);
    }

    let cmd = (!rest.is_empty()).then(|| rest.remove(0));
    match cmd.as_deref() {
        None => cmd_interactive(&dev, &discover, &args),
        Some("list") => cmd_list(&dev),
        Some("info") => cmd_info(&dev),
        Some("m3u") => cmd_m3u(&dev, rest.first().map(String::as_str)),
        Some("play") if rest.is_empty() => Err("play needs a channel, e.g. `hdhr play 7.1`".into()),
        Some("play") => cmd_play(&dev, &rest.join(" "), &args),
        Some(other) => Err(format!("unknown command {other:?}")),
    }
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_stream_host_keeps_stream_port() {
        let d = Device::new("192.0.2.10:8080");
        assert_eq!(d.base, "http://192.0.2.10:8080");
        assert_eq!(d.fix_url("http://192.0.2.50:5004/auto/v7.1"), "http://192.0.2.10:5004/auto/v7.1");
    }

    #[test]
    fn accepts_scheme_and_ipv6() {
        assert_eq!(Device::new("http://hdhr.local/").base, "http://hdhr.local");
        let d = Device::new("[fe80::1]:80");
        assert_eq!(d.fix_url("http://192.0.2.4:5004/auto/v2"), "http://[fe80::1]:5004/auto/v2");
    }

    #[test]
    fn channel_lookup() {
        let ch = |n: &str, name: &str| Channel { guide_number: n.into(), guide_name: name.into(), ..Default::default() };
        let chans = vec![ch("2.1", "KCBS-HD"), ch("4.1", "KNBC-HD"), ch("7", "KABC")];
        assert_eq!(find_channel(&chans, "7").unwrap().guide_name, "KABC");
        assert_eq!(find_channel(&chans, "kcb").unwrap().guide_number, "2.1");
        assert!(find_channel(&chans, "K").is_none());
        assert_eq!(filter_chans(&chans, "hd").len(), 2);
    }
}
