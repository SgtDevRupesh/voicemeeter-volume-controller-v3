//! Pure behaviour ported from v2. No Win32 here, so all of it is unit tested.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Settings {
    pub polling_rate_ms: i32, // unused since v3 (volume is event driven); kept so v2 files round-trip
    pub gain_min: i32,
    pub gain_max: i32,
    pub start_with_windows: bool,
    #[serde(rename = "LimitDbGainTo0")]
    pub limit_db_gain_to_0: bool,
    pub linear_volume_scale: bool,
    pub sync_mute: bool,
    pub remember_volume: bool,
    pub apply_volume_fix: bool,
    pub apply_crackle_fix: bool,
    pub restart_audio_engine_on_device_change: bool,
    pub restart_audio_engine_on_any_device_change: bool,
    pub restart_audio_engine_on_resume: bool,
    pub restart_audio_engine_on_app_launch: bool,
    pub initial_volume: Option<i32>,
    pub audiodg_priority: u32,
    pub audiodg_affinity: usize,
    pub device_blacklist: Vec<String>,
    pub bound_strips: BTreeSet<u8>,
    pub bound_buses: BTreeSet<u8>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            polling_rate_ms: 100,
            gain_min: -60,
            gain_max: 12,
            start_with_windows: true,
            limit_db_gain_to_0: false,
            linear_volume_scale: false,
            sync_mute: true,
            remember_volume: false,
            apply_volume_fix: false,
            apply_crackle_fix: false,
            restart_audio_engine_on_device_change: false,
            restart_audio_engine_on_any_device_change: false,
            restart_audio_engine_on_resume: false,
            restart_audio_engine_on_app_launch: false,
            initial_volume: None,
            audiodg_priority: 128,
            audiodg_affinity: 2,
            device_blacklist: ["Microsoft Streaming Service Proxy", "Volume", "Xvd"].map(String::from).to_vec(),
            bound_strips: BTreeSet::new(),
            bound_buses: BTreeSet::new(),
        }
    }
}

/// None for unreadable JSON. Tolerates the UTF-8 BOM that Windows editors add.
pub fn parse_settings(json: &str) -> Option<Settings> {
    serde_json::from_str(json.trim_start_matches('\u{feff}')).ok()
}

pub fn gain_db(volume: i32, s: &Settings) -> f64 {
    let min = s.gain_min as f64;
    let max = if s.limit_db_gain_to_0 { 0.0 } else { s.gain_max as f64 };
    let gain = if s.linear_volume_scale {
        volume as f64 * (max - min) / 100.0 + min
    } else {
        (20.0 * (volume as f64 / 100.0).log10() + max).max(min) // log10(0) = -inf, clamped to min
    };
    (gain * 10.0).round() / 10.0
}

pub fn counts_as_device(name: &str, blacklist: &[String]) -> bool {
    let name_lower = name.to_lowercase();
    !name.is_empty() && !blacklist.iter().any(|b| b.to_lowercase() == name_lower)
}

/// Records the new count; true when it differs from a previously known one and is not zero.
pub fn count_changed(last: &mut Option<usize>, now: usize) -> bool {
    last.replace(now).is_some_and(|old| old != now && now > 0)
}

/// Some(previous volume) when a jump to 100% looks like a driver glitch.
pub fn spike_revert(new: i32, last: Option<i32>, quiet_ms: u128, s: &Settings) -> Option<i32> {
    last.filter(|_| s.apply_volume_fix && new == 100 && quiet_ms >= 1000 && s.initial_volume != Some(100))
}

/// "Label : <Device>", with `&` doubled so the menu shows it instead of underlining.
pub fn binding_label(fallback: &str, label: &str, device: &str) -> String {
    let base = if label.trim().is_empty() { fallback } else { label.trim() };
    let text = match device.trim() {
        "" => base.to_string(),
        device => format!("{base} : <{device}>"),
    };
    text.replace('&', "&&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_v2_settings_file_and_writes_the_same_keys() {
        let v2 = "\u{feff}{\"LimitDbGainTo0\":true,\"LinearVolumeScale\":true,\"InitialVolume\":null,\"BoundStrips\":[],\"BoundBuses\":[2,0,1]}";
        let s = parse_settings(v2).unwrap();
        assert!(s.limit_db_gain_to_0 && s.linear_volume_scale && s.sync_mute);
        assert_eq!(s.bound_buses.iter().copied().collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(s.gain_min, -60, "missing keys take v2 defaults");
        let out = serde_json::to_string(&s).unwrap();
        for key in ["\"LimitDbGainTo0\"", "\"PollingRateMs\"", "\"AudiodgAffinity\"", "\"RestartAudioEngineOnAnyDeviceChange\""] {
            assert!(out.contains(key), "{key}");
        }
    }

    #[test]
    fn corrupt_settings_are_rejected() {
        assert_eq!(parse_settings("{oops"), None);
    }

    #[test]
    fn linear_gain() {
        let mut s = Settings { linear_volume_scale: true, ..Default::default() };
        assert_eq!((gain_db(0, &s), gain_db(50, &s), gain_db(100, &s)), (-60.0, -24.0, 12.0));
        s.limit_db_gain_to_0 = true;
        assert_eq!((gain_db(50, &s), gain_db(100, &s)), (-30.0, 0.0));
    }

    #[test]
    fn logarithmic_gain() {
        let s = Settings::default();
        assert_eq!((gain_db(0, &s), gain_db(50, &s), gain_db(100, &s)), (-60.0, 6.0, 12.0));
    }

    #[test]
    fn blacklist_is_whole_name_and_ignores_case() {
        let list = Settings::default().device_blacklist;
        assert!(!counts_as_device("volume", &list));
        assert!(!counts_as_device("", &list));
        assert!(counts_as_device("Volume Control", &list));
    }

    #[test]
    fn restart_only_on_a_real_change() {
        let mut last = None;
        assert!(!count_changed(&mut last, 5), "first reading is the baseline");
        assert!(!count_changed(&mut last, 5));
        assert!(count_changed(&mut last, 6));
        assert!(!count_changed(&mut last, 0), "zero devices never restarts");
        assert_eq!(last, Some(0));
    }

    #[test]
    fn spike_detection() {
        let mut s = Settings { apply_volume_fix: true, ..Default::default() };
        assert_eq!(spike_revert(100, Some(30), 1000, &s), Some(30));
        assert_eq!(spike_revert(100, Some(30), 999, &s), None, "user is dragging the slider");
        assert_eq!(spike_revert(99, Some(30), 5000, &s), None);
        assert_eq!(spike_revert(100, None, 5000, &s), None);
        s.initial_volume = Some(100);
        assert_eq!(spike_revert(100, Some(30), 5000, &s), None);
        s = Settings::default();
        assert_eq!(spike_revert(100, Some(30), 5000, &s), None, "off by default");
    }

    #[test]
    fn menu_labels() {
        assert_eq!(binding_label("Input Strip 0", "  ", ""), "Input Strip 0");
        assert_eq!(binding_label("Output Bus 1", " Desk ", "Mic & Line"), "Desk : <Mic && Line>");
    }
}
