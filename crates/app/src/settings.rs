//! User settings, stored with the window state under [`STORAGE_KEY`]. Every field has a
//! default, so settings from an older version (or none) still load.

use serde::{Deserialize, Serialize};

pub const STORAGE_KEY: &str = "settings";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The tuner address, saved only after it answered once.
    pub host: Option<String>,
    /// Selected (not played) at the next launch.
    pub last_channel: Option<String>,
    /// 0–1.
    pub volume: f32,
    pub muted: bool,
    /// Extra delay for the sound path (Bluetooth, AirPlay), −500…+500 ms. Positive means
    /// the sound is heard later, so the picture waits for it.
    pub audio_delay_ms: i32,
    /// Try the GPU's video decoder first.
    pub hw_decoding: bool,
    /// Audio language picked last (ISO 639, e.g. `spa`), preferred on every channel.
    pub language: Option<String>,
    pub favorites_only: bool,
    /// The now-playing strip above the controls is open.
    pub guide_strip: bool,
    /// The empty-lineup scan prompt was answered, or a scan has finished.
    pub scanned: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            host: None,
            last_channel: None,
            volume: 0.8,
            muted: false,
            audio_delay_ms: 0,
            hw_decoding: true,
            language: None,
            favorites_only: false,
            guide_strip: true,
            scanned: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let s = Settings {
            host: Some("192.0.2.10".into()),
            last_channel: Some("7.1".into()),
            volume: 0.3,
            muted: true,
            audio_delay_ms: -120,
            hw_decoding: false,
            language: Some("spa".into()),
            favorites_only: true,
            guide_strip: false,
            scanned: true,
        };
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), s);
    }

    #[test]
    fn old_or_partial_settings_load_with_defaults() {
        let s: Settings = serde_json::from_str(r#"{"host":"192.0.2.10","unknown":1}"#).unwrap();
        assert_eq!(s.host.as_deref(), Some("192.0.2.10"));
        assert_eq!(s.volume, 0.8);
        assert!(s.hw_decoding);
        assert!(s.guide_strip);
        assert!(!s.scanned);
    }
}
