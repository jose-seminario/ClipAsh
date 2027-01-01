//! Configuration schema, validation, hotkey parsing, NTFS sanitization, and safe hot-reload
//! (Spec v3.1: I6, I7, I10, I13, M2, M8, A1, A2, A4, A5, A6).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Default replay buffer duration in seconds (M8).
pub const DEFAULT_CLIP_DURATION_SECS: u32 = 30;
/// Minimum allowed replay buffer duration in seconds (I13, M8).
pub const MIN_CLIP_DURATION_SECS: u32 = 5;
/// Maximum allowed replay buffer duration in seconds (M8).
pub const MAX_CLIP_DURATION_SECS: u32 = 120;
/// Hard cap for `previous_ring` RAM retention across resolution changes (I7).
#[allow(dead_code)]
pub const MAX_PREVIOUS_RING_SECS: u32 = 60;

/// Default audio bitrate in kbps (A4).
pub const DEFAULT_AUDIO_BITRATE_KBPS: u32 = 192;
/// Minimum allowed audio bitrate in kbps (A4).
pub const MIN_AUDIO_BITRATE_KBPS: u32 = 128;
/// Maximum allowed audio bitrate in kbps (A4).
pub const MAX_AUDIO_BITRATE_KBPS: u32 = 320;

/// Minimum allowed manual video bitrate override in Mbps.
pub const MIN_VIDEO_BITRATE_MBPS: u32 = 5;
/// Maximum allowed manual video bitrate override in Mbps (supports 144/240 fps & 4K grading).
pub const MAX_VIDEO_BITRATE_MBPS: u32 = 250;

/// Default global hotkey string (A2).
pub const DEFAULT_HOTKEY: &str = "Ctrl+Shift+F9";
/// Default PDH GPU 3D+Compute utilization threshold (I6).
pub const DEFAULT_GPU_3D_THRESHOLD: f32 = 8.0;
/// Maximum length of a sanitized NTFS file/folder slug (A6).
pub const MAX_NTFS_SLUG_LEN: usize = 64;

/// Win32 `MOD_ALT` constant.
pub const MOD_ALT: u32 = 0x0001;
/// Win32 `MOD_CONTROL` constant.
pub const MOD_CONTROL: u32 = 0x0002;
/// Win32 `MOD_SHIFT` constant.
pub const MOD_SHIFT: u32 = 0x0004;
/// Win32 `MOD_WIN` constant.
pub const MOD_WIN: u32 = 0x0008;

/// Default process blacklist excluding browsers, IDEs, players, shell, and overlays (M2).
pub const DEFAULT_EXCLUDED_PROCESSES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vlc.exe",
    "mpv.exe",
    "PotPlayerMini64.exe",
    "PotPlayer64.exe",
    "explorer.exe",
    "ApplicationFrameHost.exe",
    "Discord.exe",
    "obs64.exe",
    "SearchApp.exe",
    "ShellExperienceHost.exe",
    "StartMenuExperienceHost.exe",
    "LockApp.exe",
    "TextInputHost.exe",
    "steamwebhelper.exe",
    "GameBar.exe",
    "GameBarFTServer.exe",
    "Antigravity.exe",
    "Code.exe",
    "Cursor.exe",
    "devenv.exe",
    "WindowsTerminal.exe",
    "Taskmgr.exe",
    "Spotify.exe",
    "WhatsApp.exe",
    "Telegram.exe",
    "Notion.exe",
];

/// Non-game desktop/IDE apps always excluded unless explicitly added to `include_processes`.
pub const ALWAYS_NON_GAME_PROCESSES: &[&str] = &[
    "explorer.exe",
    "ApplicationFrameHost.exe",
    "Antigravity.exe",
    "Code.exe",
    "Cursor.exe",
    "WindowsTerminal.exe",
    "Taskmgr.exe",
    "SearchApp.exe",
    "ShellExperienceHost.exe",
    "StartMenuExperienceHost.exe",
    "LockApp.exe",
    "TextInputHost.exe",
];

/// Reserved Windows device names prohibited on NTFS (A6).
const RESERVED_NTFS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Errors produced while parsing or validating configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Toml(String),
    Validation(String),
    InvalidHotkey(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(msg) => write!(f, "config parse error: {msg}"),
            Self::Validation(msg) => write!(f, "config validation error: {msg}"),
            Self::InvalidHotkey(msg) => write!(f, "invalid hotkey: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Capture activation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    #[default]
    Auto,
    AlwaysOn,
    Paused,
}

/// Target monitor selection: `"auto"` or a zero-based monitor index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MonitorTarget {
    #[default]
    Auto,
    Index(u32),
}

impl Serialize for MonitorTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Index(idx) => serializer.serialize_u32(*idx),
        }
    }
}

impl<'de> Deserialize<'de> for MonitorTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = MonitorTarget;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(r#""auto" or a non-negative integer monitor index"#)
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v.eq_ignore_ascii_case("auto") {
                    Ok(MonitorTarget::Auto)
                } else {
                    Err(E::custom(format!("expected \"auto\", got \"{v}\"")))
                }
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                u32::try_from(v)
                    .map(MonitorTarget::Index)
                    .map_err(|_| E::custom(format!("monitor index out of range: {v}")))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u32::try_from(v)
                    .map(MonitorTarget::Index)
                    .map_err(|_| E::custom(format!("monitor index must be >= 0, got {v}")))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// User preference for the video encoder codec (A4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecPref {
    #[default]
    Auto,
    H264,
    Hevc,
}

/// Quality & editing compatibility preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreset {
    /// Standard high quality (25 / 45 / 75 Mbps @ 60 fps, 192 kbps AAC).
    Balanced,
    /// Maximum NVENC fidelity (50 / 80 / 120 Mbps @ 60 fps, 256 kbps AAC).
    #[default]
    Ultra,
    /// TikTok HD upload profile: H.264 High Profile, BT.709 + pasp 1:1, faststart, 0 B-frames,
    /// crisp 45 / 75 / 110 Mbps @ 60 fps, 256 kbps AAC-LC.
    TiktokHd,
    /// DaVinci Resolve Free & Studio color-grading profile: H.264 High Profile, 0 B-frames,
    /// BT.709 + pasp 1:1, 65 / 100 / 150 Mbps @ 60 fps (scales up to 240 fps), 320 kbps AAC-LC.
    DavinciGrading,
}

/// Concrete codec chosen after probing hardware support and capture height.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedVideoCodec {
    H264,
    Hevc,
}

/// Parsed Win32 global hotkey specification (A2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySpec {
    pub modifiers: u32,
    pub vk: u16,
}

/// Estimated memory footprint for active and previous ring buffers (I7).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamEstimate {
    pub active_bytes: u64,
    pub previous_peak_bytes: u64,
    pub total_peak_bytes: u64,
}

/// Top-level `config.toml` schema.
///
/// Uses `deny_unknown_fields` so typos fail validation cleanly during hot-reload instead of
/// silently falling back to defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub mode: CaptureMode,
    pub monitor: MonitorTarget,
    pub hotkey: String,
    pub clip_duration_secs: u32,
    pub fps: u32,
    pub quality_preset: QualityPreset,
    pub video_codec: VideoCodecPref,
    pub video_bitrate_mbps: Option<u32>,
    pub audio_bitrate_kbps: u32,
    pub record_mic: bool,
    pub freeze_on_occlusion: bool,
    pub gpu_3d_threshold: f32,
    pub output_dir: PathBuf,
    pub max_disk_quota_gb: Option<u64>,
    pub include_processes: Vec<String>,
    pub exclude_processes: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: CaptureMode::default(),
            monitor: MonitorTarget::default(),
            hotkey: DEFAULT_HOTKEY.to_string(),
            clip_duration_secs: DEFAULT_CLIP_DURATION_SECS,
            fps: 60,
            quality_preset: QualityPreset::default(),
            video_codec: VideoCodecPref::default(),
            video_bitrate_mbps: None,
            audio_bitrate_kbps: DEFAULT_AUDIO_BITRATE_KBPS,
            record_mic: false,
            freeze_on_occlusion: true,
            gpu_3d_threshold: DEFAULT_GPU_3D_THRESHOLD,
            output_dir: PathBuf::from("Clips"),
            max_disk_quota_gb: None,
            include_processes: Vec::new(),
            exclude_processes: DEFAULT_EXCLUDED_PROCESSES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

impl Config {
    /// Parses a TOML configuration string and validates every field.
    #[allow(dead_code)]
    pub fn from_toml_str(src: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(src).map_err(|e| ConfigError::Toml(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates and persists this configuration atomically to `path` (`*.tmp` + `sync_all()` +
    /// `rename`), guaranteeing crash/power-loss safety across app restarts and PC reboots.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| ConfigError::Validation(e.to_string()))?;
        }
        let serialized =
            toml::to_string_pretty(self).map_err(|e| ConfigError::Toml(e.to_string()))?;

        // Skip disk write if identical content is already persisted (avoids needless hot-reloads).
        if fs::read_to_string(path).is_ok_and(|existing| existing == serialized) {
            return Ok(());
        }

        let mut tmp_name = path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp_path = PathBuf::from(tmp_name);

        let write_res = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(serialized.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigError::Validation(format!(
                "no se pudo guardar config.toml: {err}"
            )));
        }

        // On Windows, `fs::rename` replaces existing destination atomically via MoveFileExW.
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigError::Validation(format!(
                "no se pudo reemplazar config.toml: {err}"
            )));
        }
        Ok(())
    }

    /// Validates ranges, hotkey syntax, and invariants.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let _ = parse_hotkey(&self.hotkey)?;

        if !(MIN_CLIP_DURATION_SECS..=MAX_CLIP_DURATION_SECS).contains(&self.clip_duration_secs) {
            return Err(ConfigError::Validation(format!(
                "clip_duration_secs must be in {MIN_CLIP_DURATION_SECS}..={MAX_CLIP_DURATION_SECS}"
            )));
        }

        if !matches!(self.fps, 30 | 60 | 120 | 144 | 240) {
            return Err(ConfigError::Validation(format!(
                "fps must be 30, 60, 120, 144, or 240 (got {})",
                self.fps
            )));
        }

        if let Some(mbps) = self.video_bitrate_mbps {
            if !(MIN_VIDEO_BITRATE_MBPS..=MAX_VIDEO_BITRATE_MBPS).contains(&mbps) {
                return Err(ConfigError::Validation(format!(
                    "video_bitrate_mbps must be in \
                     {MIN_VIDEO_BITRATE_MBPS}..={MAX_VIDEO_BITRATE_MBPS}"
                )));
            }
        }

        if !(MIN_AUDIO_BITRATE_KBPS..=MAX_AUDIO_BITRATE_KBPS).contains(&self.audio_bitrate_kbps) {
            return Err(ConfigError::Validation(format!(
                "audio_bitrate_kbps must be in \
                 {MIN_AUDIO_BITRATE_KBPS}..={MAX_AUDIO_BITRATE_KBPS}"
            )));
        }

        if !self.gpu_3d_threshold.is_finite() || !(0.0..=100.0).contains(&self.gpu_3d_threshold) {
            return Err(ConfigError::Validation(
                "gpu_3d_threshold must be a finite value in 0.0..=100.0".to_string(),
            ));
        }

        if self.output_dir.as_os_str().is_empty() {
            return Err(ConfigError::Validation(
                "output_dir must not be empty".to_string(),
            ));
        }

        if let Some(quota) = self.max_disk_quota_gb {
            if quota == 0 {
                return Err(ConfigError::Validation(
                    "max_disk_quota_gb must be >= 1 when set".to_string(),
                ));
            }
        }

        Ok(())
    }

    /// Parses and returns the configured global hotkey specification.
    #[allow(dead_code)]
    pub fn hotkey_spec(&self) -> Result<HotkeySpec, ConfigError> {
        parse_hotkey(&self.hotkey)
    }

    /// Resolves the concrete video codec for the given frame height and hardware capability (A4).
    ///
    /// In [`QualityPreset::DavinciGrading`] and [`QualityPreset::TiktokHd`] with
    /// `video_codec = "auto"`, selects H.264 High Profile for 100% native compatibility across
    /// DaVinci Resolve Free/Studio and TikTok.
    #[allow(dead_code)]
    pub fn resolve_video_codec(&self, height: u32, hevc_supported: bool) -> ResolvedVideoCodec {
        match self.video_codec {
            VideoCodecPref::H264 => ResolvedVideoCodec::H264,
            VideoCodecPref::Hevc => {
                if hevc_supported {
                    ResolvedVideoCodec::Hevc
                } else {
                    ResolvedVideoCodec::H264
                }
            }
            VideoCodecPref::Auto => {
                if matches!(
                    self.quality_preset,
                    QualityPreset::DavinciGrading | QualityPreset::TiktokHd
                ) {
                    ResolvedVideoCodec::H264
                } else if height >= 1440 && hevc_supported {
                    ResolvedVideoCodec::Hevc
                } else {
                    ResolvedVideoCodec::H264
                }
            }
        }
    }

    /// Returns the effective video bitrate in Mbps (manual override or preset/resolution/FPS
    /// default — automatically scales upward for 120/144/240 FPS so per-frame quality never drops).
    pub fn effective_video_bitrate_mbps(&self, _width: u32, height: u32) -> u32 {
        if let Some(mbps) = self.video_bitrate_mbps {
            return mbps;
        }
        let base_60: u32 = match self.quality_preset {
            QualityPreset::Balanced => {
                if height >= 2160 {
                    75
                } else if height >= 1440 {
                    45
                } else {
                    25
                }
            }
            QualityPreset::TiktokHd => {
                if height >= 2160 {
                    110
                } else if height >= 1440 {
                    75
                } else {
                    45
                }
            }
            QualityPreset::Ultra => {
                if height >= 2160 {
                    120
                } else if height >= 1440 {
                    80
                } else {
                    50
                }
            }
            QualityPreset::DavinciGrading => {
                if height >= 2160 {
                    150
                } else if height >= 1440 {
                    100
                } else {
                    65
                }
            }
        };

        // Scale bitrate smoothly for high-FPS recording (> 60 fps) so per-frame detail never drops.
        let scaled = match self.fps {
            240 => (base_60.saturating_mul(22)) / 10, // 2.2x (inter-frame redundancy keeps quality peak)
            144 => (base_60.saturating_mul(17)) / 10, // 1.7x
            120 => (base_60.saturating_mul(15)) / 10, // 1.5x
            30 => (base_60.saturating_mul(7)) / 10,   // 0.7x
            _ => base_60,
        };
        scaled.clamp(MIN_VIDEO_BITRATE_MBPS, MAX_VIDEO_BITRATE_MBPS)
    }

    /// Returns effective audio bitrate in kbps, boosting to 320 kbps for DaVinci Grading preset.
    pub fn effective_audio_bitrate_kbps(&self) -> u32 {
        match self.quality_preset {
            QualityPreset::DavinciGrading => self.audio_bitrate_kbps.max(320),
            QualityPreset::Ultra | QualityPreset::TiktokHd => self.audio_bitrate_kbps.max(256),
            QualityPreset::Balanced => self.audio_bitrate_kbps,
        }
    }

    /// Estimates ring-buffer RAM usage, accounting for the `previous_ring` 60 s cap (I7).
    #[allow(dead_code)]
    pub fn estimated_ram_bytes(&self, width: u32, height: u32) -> RamEstimate {
        let video_bps = u64::from(self.effective_video_bitrate_mbps(width, height)) * 1_000_000;
        let audio_tracks = if self.record_mic { 2_u64 } else { 1_u64 };
        let audio_bps = u64::from(self.audio_bitrate_kbps) * 1_000 * audio_tracks;
        let bytes_per_sec = (video_bps + audio_bps) / 8;

        // Ring holds `clip_duration + 2 s` safety margin.
        let active_secs = u64::from(self.clip_duration_secs) + 2;
        let previous_secs = u64::from(self.clip_duration_secs.min(MAX_PREVIOUS_RING_SECS));

        let active_bytes = active_secs * bytes_per_sec;
        let previous_peak_bytes = previous_secs * bytes_per_sec;

        RamEstimate {
            active_bytes,
            previous_peak_bytes,
            total_peak_bytes: active_bytes + previous_peak_bytes,
        }
    }
}

/// Safe hot-reload store that retains the last valid configuration on errors (I10).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ConfigStore {
    last_good: Arc<Config>,
}

#[allow(dead_code)]
impl ConfigStore {
    /// Creates a store seeded with an already-validated configuration.
    pub fn new(initial: Config) -> Result<Self, ConfigError> {
        initial.validate()?;
        Ok(Self {
            last_good: Arc::new(initial),
        })
    }

    /// Returns a cheap handle to the current valid configuration.
    pub fn current(&self) -> Arc<Config> {
        Arc::clone(&self.last_good)
    }

    /// Attempts to parse and validate `src`; preserves `last_good` on any error.
    pub fn reload_from_str(&mut self, src: &str) -> Result<Arc<Config>, ConfigError> {
        let next = Config::from_toml_str(src)?;
        let handle = Arc::new(next);
        self.last_good = Arc::clone(&handle);
        Ok(handle)
    }
}

/// Parses a human-readable hotkey string such as `"Ctrl+Shift+F9"` into Win32 flags + VK (A2).
pub fn parse_hotkey(raw: &str) -> Result<HotkeySpec, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidHotkey("empty hotkey string".into()));
    }

    let mut modifiers: u32 = 0;
    let mut main_key: Option<(u16, bool)> = None;

    for part in trimmed.split('+') {
        let token = part.trim();
        if token.is_empty() {
            return Err(ConfigError::InvalidHotkey(format!(
                "empty token in \"{raw}\""
            )));
        }

        let upper = token.to_ascii_uppercase();
        if let Some(flag) = modifier_flag(&upper) {
            if (modifiers & flag) != 0 {
                return Err(ConfigError::InvalidHotkey(format!(
                    "duplicate modifier \"{token}\""
                )));
            }
            modifiers |= flag;
            continue;
        }

        if main_key.is_some() {
            return Err(ConfigError::InvalidHotkey(format!(
                "multiple main keys in \"{raw}\""
            )));
        }

        main_key = Some(parse_main_key(&upper)?);
    }

    let (vk, requires_modifier) = main_key
        .ok_or_else(|| ConfigError::InvalidHotkey(format!("missing main key in \"{raw}\"")))?;

    if requires_modifier && modifiers == 0 {
        return Err(ConfigError::InvalidHotkey(format!(
            "alphanumeric key in \"{raw}\" requires at least one modifier"
        )));
    }

    Ok(HotkeySpec { modifiers, vk })
}

fn modifier_flag(upper: &str) -> Option<u32> {
    match upper {
        "CTRL" | "CONTROL" => Some(MOD_CONTROL),
        "ALT" => Some(MOD_ALT),
        "SHIFT" => Some(MOD_SHIFT),
        "WIN" | "SUPER" => Some(MOD_WIN),
        _ => None,
    }
}

/// Returns `(vk_code, requires_modifier)`.
fn parse_main_key(upper: &str) -> Result<(u16, bool), ConfigError> {
    if let Some(num) = upper.strip_prefix('F') {
        if let Ok(n) = num.parse::<u16>() {
            if (1..=24).contains(&n) {
                // VK_F1 = 0x70
                return Ok((0x70 + (n - 1), false));
            }
        }
    }

    if let Some(num) = upper.strip_prefix("NUMPAD") {
        if let Ok(n) = num.parse::<u16>() {
            if n <= 9 {
                // VK_NUMPAD0 = 0x60
                return Ok((0x60 + n, false));
            }
        }
    }

    if upper.len() == 1 {
        let b = upper.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Ok((u16::from(b), true));
        }
    }

    let special = match upper {
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "PAUSE" => 0x13,
        "PRINTSCREEN" => 0x2C,
        "SCROLLLOCK" => 0x91,
        _ => {
            return Err(ConfigError::InvalidHotkey(format!(
                "unsupported key \"{upper}\""
            )));
        }
    };

    Ok((special, false))
}

/// Decodes a UTF-16 `FileDescription` slice up to the first NUL terminator, replacing invalid
/// surrogates (`U+FFFD`) with `'_'` (A5).
#[allow(dead_code)]
pub fn decode_utf16_description(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end]).replace('\u{FFFD}', "_")
}

/// Sanitizes an arbitrary string into a safe NTFS folder/file slug (A6).
///
/// Also strips invisible zero-width format characters (e.g. `U+200B` inserted by Call of Duty /
/// Warzone window titles) and trademark symbols (`®`, `™`).
#[allow(dead_code)]
pub fn sanitize_ntfs_name(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        if matches!(
            ch,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{FEFF}' | '®' | '™'
        ) {
            continue;
        }
        if code <= 0x1F || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return "Game".to_string();
    }

    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let is_reserved = RESERVED_NTFS_NAMES
        .iter()
        .any(|res| stem.eq_ignore_ascii_case(res));

    let with_prefix = if is_reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    let truncated: String = with_prefix.chars().take(MAX_NTFS_SLUG_LEN).collect();
    let final_slug = truncated.trim_end_matches(['.', ' ']);
    if final_slug.is_empty() {
        "Game".to_string()
    } else {
        final_slug.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let cfg = Config::default();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.clip_duration_secs, 30);
        assert_eq!(cfg.audio_bitrate_kbps, 192);
        assert_eq!(cfg.hotkey, "Ctrl+Shift+F9");
        assert!(cfg.exclude_processes.contains(&"GameBar.exe".to_string()));
        assert!(cfg.exclude_processes.contains(&"SearchApp.exe".to_string()));
    }

    #[test]
    fn partial_toml_uses_defaults_and_rejects_unknown_fields() {
        let cfg = Config::from_toml_str("clip_duration_secs = 60\nrecord_mic = true\n").unwrap();
        assert_eq!(cfg.clip_duration_secs, 60);
        assert!(cfg.record_mic);
        assert_eq!(cfg.audio_bitrate_kbps, 192);

        let err = Config::from_toml_str("clip_duraton = 60\n").unwrap_err();
        assert!(matches!(err, ConfigError::Toml(_)));
    }

    #[test]
    fn validates_numeric_boundaries() {
        for (secs, ok) in [(4, false), (5, true), (120, true), (121, false)] {
            let cfg = Config {
                clip_duration_secs: secs,
                ..Config::default()
            };
            assert_eq!(cfg.validate().is_ok(), ok);
        }

        for (kbps, ok) in [(127, false), (128, true), (320, true), (321, false)] {
            let cfg = Config {
                audio_bitrate_kbps: kbps,
                ..Config::default()
            };
            assert_eq!(cfg.validate().is_ok(), ok);
        }

        for (fps, ok) in [
            (24, false),
            (30, true),
            (60, true),
            (120, true),
            (144, true),
            (240, true),
            (300, false),
        ] {
            let cfg = Config {
                fps,
                ..Config::default()
            };
            assert_eq!(cfg.validate().is_ok(), ok);
        }

        for bad in [f32::NAN, -0.1, 100.1] {
            let cfg = Config {
                gpu_3d_threshold: bad,
                ..Config::default()
            };
            assert!(cfg.validate().is_err());
        }
    }

    #[test]
    fn monitor_target_serde() {
        let auto = Config::from_toml_str("monitor = \"auto\"\n").unwrap();
        assert_eq!(auto.monitor, MonitorTarget::Auto);

        let idx = Config::from_toml_str("monitor = 2\n").unwrap();
        assert_eq!(idx.monitor, MonitorTarget::Index(2));

        assert!(Config::from_toml_str("monitor = \"primary\"\n").is_err());
        assert!(Config::from_toml_str("monitor = -1\n").is_err());
    }

    #[test]
    fn auto_codec_selection_rules() {
        let cfg = Config::default();
        assert_eq!(
            cfg.resolve_video_codec(1080, true),
            ResolvedVideoCodec::H264
        );
        assert_eq!(
            cfg.resolve_video_codec(1440, true),
            ResolvedVideoCodec::Hevc
        );
        assert_eq!(
            cfg.resolve_video_codec(1440, false),
            ResolvedVideoCodec::H264
        );
        assert_eq!(
            cfg.resolve_video_codec(2160, true),
            ResolvedVideoCodec::Hevc
        );

        let hevc = Config {
            video_codec: VideoCodecPref::Hevc,
            ..Config::default()
        };
        assert_eq!(
            hevc.resolve_video_codec(1080, true),
            ResolvedVideoCodec::Hevc
        );
        assert_eq!(
            hevc.resolve_video_codec(1080, false),
            ResolvedVideoCodec::H264
        );
    }

    #[test]
    fn hotkey_parser_accepts_valid_and_rejects_invalid() {
        let spec = parse_hotkey("ctrl + shift + f9").unwrap();
        assert_eq!(spec.modifiers, MOD_CONTROL | MOD_SHIFT);
        assert_eq!(spec.vk, 0x78);

        let solo_fn = parse_hotkey("F10").unwrap();
        assert_eq!(solo_fn.modifiers, 0);
        assert_eq!(solo_fn.vk, 0x79);

        let numpad = parse_hotkey("Alt+Numpad5").unwrap();
        assert_eq!(numpad.modifiers, MOD_ALT);
        assert_eq!(numpad.vk, 0x65);

        let letter = parse_hotkey("Win+C").unwrap();
        assert_eq!(letter.modifiers, MOD_WIN);
        assert_eq!(letter.vk, u16::from(b'C'));

        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("Ctrl+Ctrl+F9").is_err());
        assert!(parse_hotkey("Ctrl+").is_err());
        assert!(parse_hotkey("A").is_err());
        assert!(parse_hotkey("Ctrl+A+B").is_err());
        assert!(parse_hotkey("Ctrl+F25").is_err());
    }

    #[test]
    fn utf16_description_replaces_invalid_surrogates() {
        let units = [
            b'H' as u16,
            b'i' as u16,
            0xD800,
            b'!' as u16,
            0,
            b'X' as u16,
        ];
        assert_eq!(decode_utf16_description(&units), "Hi_!");
    }

    #[test]
    fn ntfs_sanitization_covers_all_rules() {
        let s = sanitize_ntfs_name("My:Game*Name?/\\<>|\n");
        assert_eq!(s, "My_Game_Name_______");
        assert_eq!(sanitize_ntfs_name("  Game...   "), "Game");
        assert_eq!(sanitize_ntfs_name("CON"), "_CON");
        assert_eq!(sanitize_ntfs_name("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_ntfs_name("COM1"), "_COM1");
        assert_eq!(sanitize_ntfs_name("lpt9.log"), "_lpt9.log");
        assert_eq!(sanitize_ntfs_name("   ...  "), "Game");

        let long_with_dot = format!("{}.rest", "A".repeat(63));
        assert_eq!(sanitize_ntfs_name(&long_with_dot), "A".repeat(63));
        assert_eq!(
            sanitize_ntfs_name("C\u{200B}a\u{200B}l\u{200B}l of Duty®"),
            "Call of Duty"
        );
    }

    #[test]
    fn hot_reload_preserves_last_good_on_error() {
        let mut store = ConfigStore::new(Config::default()).unwrap();
        let initial = store.current();
        assert!(store
            .reload_from_str("clip_duration_secs = [broken")
            .is_err());
        assert_eq!(store.current(), initial);

        let updated = store.reload_from_str("clip_duration_secs = 45\n").unwrap();
        assert_eq!(updated.clip_duration_secs, 45);
        assert_eq!(store.current().clip_duration_secs, 45);
    }

    #[test]
    fn ram_estimate_caps_previous_ring_at_60s() {
        let cfg = Config {
            clip_duration_secs: 120,
            ..Config::default()
        };
        let est = cfg.estimated_ram_bytes(2560, 1440);
        // Active = 122 s, previous = capped at 60 s.
        assert!(est.previous_peak_bytes < est.active_bytes / 2);
        assert_eq!(
            est.total_peak_bytes,
            est.active_bytes + est.previous_peak_bytes
        );
    }

    #[test]
    fn save_atomic_persists_every_field_across_restart() {
        let dir = std::env::temp_dir().join(format!("clipash_cfg_persist_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");

        let custom = Config {
            mode: CaptureMode::AlwaysOn,
            monitor: MonitorTarget::Index(1),
            hotkey: "Alt+F8".to_string(),
            clip_duration_secs: 75,
            fps: 120,
            quality_preset: QualityPreset::DavinciGrading,
            video_codec: VideoCodecPref::Hevc,
            video_bitrate_mbps: Some(55),
            audio_bitrate_kbps: 256,
            record_mic: true,
            freeze_on_occlusion: false,
            gpu_3d_threshold: 12.5,
            output_dir: PathBuf::from(r"D:\GamingClips"),
            max_disk_quota_gb: Some(50),
            include_processes: vec!["mygame.exe".to_string()],
            exclude_processes: vec!["chrome.exe".to_string()],
        };

        custom.save_atomic(&path).unwrap();
        assert!(path.exists());
        assert!(!dir.join("config.toml.tmp").exists());

        let reloaded = Config::from_toml_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(reloaded, custom);
        let _ = fs::remove_dir_all(&dir);
    }
}
