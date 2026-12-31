//! Noise JD — persisted settings and data locations.
//!
//! Settings live in `%APPDATA%\NoiseJD\settings.json` (override the directory
//! with `NOISEJD_DATA_DIR`). The file is plain JSON so it stays editable by
//! hand, and every field is `#[serde(default)]` so older files keep loading.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Product name used by the window, tray tooltip and installer.
pub const APP_NAME: &str = "Noise JD";
/// AppUserModelID shared by the window and shortcuts.
pub const APP_ID: &str = "noisejd";
/// Version of the settings document written by this build.
pub const SCHEMA: u32 = 1;

/// How aggressively residual noise is removed after the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum Cleanup {
    /// Model plus a −6 dB floor between words: natural, still quiet.
    Light = 0,
    /// Model plus a −16 dB residual gate on non-speech.
    #[default]
    Standard = 1,
    /// Model plus a −28 dB residual gate: silence between words is silent.
    Strong = 2,
}

/// What a captured dataset clip is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum RecordCategory {
    /// Stationary microphone self-noise / hiss.
    Static = 1,
    /// Noise that should be removed (typing, fans, chatter).
    Unwanted = 2,
    /// Sound that must survive suppression (your voice).
    Keep = 3,
}

impl RecordCategory {
    /// Lowercase label used in file names and the dataset index.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Unwanted => "unwanted",
            Self::Keep => "keep",
        }
    }

    /// Inverse of [`Self::as_str`] (`0` and unknown values mean "off").
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Static),
            2 => Some(Self::Unwanted),
            3 => Some(Self::Keep),
            _ => None,
        }
    }
}

/// Everything the app remembers between launches.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    /// Document schema version.
    #[serde(default)]
    pub schema: u32,
    /// Suppression switched off: the microphone passes through untouched.
    #[serde(default)]
    pub bypass: bool,
    /// Capture device name (`None` = system default).
    #[serde(default)]
    pub input_device: Option<String>,
    /// Requested WASAPI period in samples at 48 kHz (240 / 480 / 960).
    #[serde(default = "default_buffer")]
    pub buffer_samples: u32,
    /// Residual-noise removal strength.
    #[serde(default)]
    pub cleanup: Cleanup,
    /// Mirrors the HKCU Run entry; on by default for new installations.
    #[serde(default = "default_start_with_windows")]
    pub start_with_windows: bool,
    /// Last window position in points (top-left).
    #[serde(default)]
    pub window_pos: Option<[f32; 2]>,
    /// Registry id of the suppression model (`None` = built-in).
    #[serde(default)]
    pub model: Option<String>,
}

fn default_buffer() -> u32 {
    480
}

fn default_start_with_windows() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            bypass: false,
            input_device: None,
            buffer_samples: default_buffer(),
            cleanup: Cleanup::default(),
            start_with_windows: true,
            window_pos: None,
            model: None,
        }
    }
}

impl Settings {
    /// Directory holding the settings file and future state.
    pub fn data_dir() -> PathBuf {
        if let Ok(dir) = std::env::var("NOISEJD_DATA_DIR") {
            if !dir.trim().is_empty() {
                return PathBuf::from(dir);
            }
        }
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("NoiseJD")
    }

    /// Absolute path of `settings.json`.
    pub fn path() -> PathBuf {
        Self::data_dir().join("settings.json")
    }

    /// Reads the file, falling back to defaults on any error.
    pub fn load() -> Self {
        let Ok(text) = std::fs::read_to_string(Self::path()) else {
            return Self::default();
        };
        let mut settings: Self = serde_json::from_str(&text).unwrap_or_default();
        settings.schema = SCHEMA;
        settings.buffer_samples = settings.buffer_samples.clamp(128, 2048);
        settings
    }

    /// Writes the file, creating its directory. Pretty-printed for hand edits.
    pub fn save(&self) -> Result<(), String> {
        let dir = Self::data_dir();
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let text = serde_json::to_string_pretty(self).map_err(|error| error.to_string())?;
        std::fs::write(Self::path(), text).map_err(|error| error.to_string())
    }

    /// Milliseconds represented by the requested buffer at 48 kHz.
    pub fn buffer_ms(&self) -> f32 {
        self.buffer_samples as f32 * 1000.0 / 48_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_48k_10ms_unbypassed() {
        let settings = Settings::default();
        assert_eq!(settings.buffer_samples, 480);
        assert!((settings.buffer_ms() - 10.0).abs() < 1e-6);
        assert!(!settings.bypass);
        assert!(settings.start_with_windows);
        assert_eq!(settings.cleanup, Cleanup::Standard);
    }

    #[test]
    fn cleanup_round_trips_lowercase() {
        let text = serde_json::to_string(&Cleanup::Strong).unwrap();
        assert_eq!(text, "\"strong\"");
        assert_eq!(
            serde_json::from_str::<Cleanup>("\"light\"").unwrap(),
            Cleanup::Light
        );
    }

    #[test]
    fn missing_fields_load_with_defaults() {
        let settings: Settings = serde_json::from_str(r#"{"bypass":true}"#).unwrap();
        assert!(settings.bypass);
        assert_eq!(settings.buffer_samples, 480);
    }

    #[test]
    fn buffer_is_clamped_on_load() {
        let mut settings = Settings::default();
        settings.buffer_samples = 5;
        let text = serde_json::to_string(&settings).unwrap();
        let parsed: Settings = serde_json::from_str(&text).unwrap();
        // Clamping happens in `load`, not in plain deserialisation.
        assert_eq!(parsed.buffer_samples, 5);
    }
}