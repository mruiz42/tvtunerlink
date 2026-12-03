//! The tuner's JSON shapes. Every field the tuner can leave out is optional: on the FLEX
//! DUO, `HD`, `Favorite`, `DRM` and the signal fields appear only when true or known, and
//! one lineup entry may have no codec fields at all.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `discover.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Discover {
    pub friendly_name: Option<String>,
    pub model_number: Option<String>,
    pub firmware_name: Option<String>,
    pub firmware_version: Option<String>,
    #[serde(rename = "DeviceID")]
    pub device_id: Option<String>,
    pub tuner_count: Option<u32>,
    /// Present only when a firmware upgrade is available.
    pub upgrade_available: Option<Value>,
    #[serde(rename = "BaseURL")]
    pub base_url: Option<String>,
    #[serde(rename = "LineupURL")]
    pub lineup_url: Option<String>,
    /// Short-lived token for the SiliconDust program guide. Missing on some firmware;
    /// the guide is optional and live TV does not need it.
    #[serde(rename = "DeviceAuth")]
    pub device_auth: Option<String>,
}

impl Discover {
    /// A name for the title bar: the friendly name, else the model, else "Tuner".
    pub fn display_name(&self) -> &str {
        self.friendly_name
            .as_deref()
            .or(self.model_number.as_deref())
            .unwrap_or("Tuner")
    }
}

/// One `lineup.json` entry.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Channel {
    pub guide_number: String,
    pub guide_name: String,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    #[serde(rename = "HD")]
    pub hd: Value,
    #[serde(rename = "DRM")]
    pub drm: Value,
    pub favorite: Value,
    pub signal_strength: Option<u32>,
    pub signal_quality: Option<u32>,
    #[serde(rename = "URL")]
    pub url: String,
}

impl Channel {
    pub fn is_hd(&self) -> bool {
        truthy(&self.hd)
    }
    pub fn is_drm(&self) -> bool {
        truthy(&self.drm)
    }
    pub fn is_favorite(&self) -> bool {
        truthy(&self.favorite)
    }
    /// Set or clear the favorite flag locally (after the tuner accepted it, or to revert).
    pub fn set_favorite(&mut self, on: bool) {
        self.favorite = if on { Value::from(1) } else { Value::Null };
    }
}

/// One `status.json` entry. An idle tuner has only `Resource`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct TunerStatus {
    pub resource: String,
    pub vct_number: Option<String>,
    pub vct_name: Option<String>,
    pub frequency: Option<u64>,
    pub signal_strength_percent: Option<u32>,
    pub signal_quality_percent: Option<u32>,
    pub symbol_quality_percent: Option<u32>,
    #[serde(rename = "TargetIP")]
    pub target_ip: Option<String>,
}

impl TunerStatus {
    /// True while the tuner is streaming to someone.
    pub fn busy(&self) -> bool {
        self.vct_number.is_some() || self.frequency.is_some_and(|f| f > 0)
    }

    /// What the tuner is showing, e.g. "7.1 KABC", or the frequency if unnamed.
    pub fn what(&self) -> Option<String> {
        if !self.busy() {
            return None;
        }
        let name = format!(
            "{} {}",
            self.vct_number.as_deref().unwrap_or(""),
            self.vct_name.as_deref().unwrap_or("")
        )
        .trim()
        .to_string();
        Some(if name.is_empty() {
            format!("{:.0} MHz", self.frequency.unwrap_or(0) as f64 / 1e6)
        } else {
            name
        })
    }
}

/// `lineup_status.json`. Idle: `ScanInProgress`, `ScanPossible`, `Source`, `SourceList`.
/// Scanning: `ScanInProgress`, `Progress`, `Found` (no source fields).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct LineupStatus {
    pub scan_in_progress: Value,
    pub scan_possible: Value,
    pub source: Option<String>,
    pub source_list: Vec<String>,
    pub progress: Option<u32>,
    pub found: Option<u32>,
}

impl LineupStatus {
    pub fn scanning(&self) -> bool {
        truthy(&self.scan_in_progress)
    }
}

/// The tuner writes flags as `1`, `true` or `"1"`; anything else (or absent) is false.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty() && s != "0",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lineup_optional_fields() {
        let json = r#"[
          {"GuideNumber":"2.1","GuideName":"FAKE-HD","VideoCodec":"MPEG2","AudioCodec":"AC3",
           "HD":1,"Favorite":1,"SignalStrength":90,"SignalQuality":80,"URL":"http://192.0.2.10:5004/auto/v2.1"},
          {"GuideNumber":"9.1","GuideName":"BARE","URL":"http://192.0.2.10:5004/auto/v9.1"}
        ]"#;
        let l: Vec<Channel> = serde_json::from_str(json).unwrap();
        assert!(l[0].is_hd() && l[0].is_favorite() && !l[0].is_drm());
        assert_eq!(l[0].signal_quality, Some(80));
        assert!(!l[1].is_hd() && l[1].video_codec.is_none());
    }

    #[test]
    fn status_and_lineup_status_shapes() {
        let s: Vec<TunerStatus> = serde_json::from_str(
            r#"[{"Resource":"tuner0"},{"Resource":"tuner1","VctNumber":"7.1","VctName":"KFAK",
                "Frequency":177000000,"SignalStrengthPercent":88,"SignalQualityPercent":90,
                "SymbolQualityPercent":100,"TargetIP":"192.0.2.20"}]"#,
        )
        .unwrap();
        assert!(!s[0].busy() && s[1].busy());
        assert_eq!(s[1].what().as_deref(), Some("7.1 KFAK"));

        let idle: LineupStatus = serde_json::from_str(
            r#"{"ScanInProgress":0,"ScanPossible":1,"Source":"Antenna","SourceList":["Antenna","Cable"]}"#,
        )
        .unwrap();
        assert!(!idle.scanning() && truthy(&idle.scan_possible));
        let scanning: LineupStatus =
            serde_json::from_str(r#"{"ScanInProgress":1,"Progress":42,"Found":17}"#).unwrap();
        assert!(scanning.scanning());
        assert_eq!((scanning.progress, scanning.found), (Some(42), Some(17)));
    }

    #[test]
    fn truthy_forms() {
        use serde_json::json;
        assert!(truthy(&json!(1)) && truthy(&json!(true)) && truthy(&json!("1")));
        assert!(!truthy(&json!(0)) && !truthy(&json!("0")) && !truthy(&json!(null)));
    }
}
