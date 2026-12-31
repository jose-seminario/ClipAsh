//! Hardware video & AAC audio encoder orchestration and persistent profile cache (Spec v3.1, B3).

pub mod mf_audio;
pub mod mf_video;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// Persistent cache avoiding repeated GPU encoder probing and AAC priming measurement on
/// every game launch (B3).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EncoderProfileCache {
    /// Cached `hevc_supported` probe keyed by `"os_build:luid_high:luid_low"`.
    pub video_hevc_support: BTreeMap<String, bool>,
    /// Cached AAC priming samples keyed by `"os_build:aac_lc:sample_rate:channels"`.
    pub aac_priming_samples: BTreeMap<String, u32>,
}

impl EncoderProfileCache {
    /// Returns `%LOCALAPPDATA%\Clipash\encoder_profile.json` (or `./encoder_profile.json`).
    pub fn default_path() -> PathBuf {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            PathBuf::from(local)
                .join("Clipash")
                .join("encoder_profile.json")
        } else {
            PathBuf::from("encoder_profile.json")
        }
    }

    /// Loads the cache from disk, returning an empty cache if missing or malformed.
    pub fn load() -> Self {
        let path = Self::default_path();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// Saves the cache atomically to disk (best-effort; failures never break recording).
    pub fn save(&self) {
        let path = Self::default_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }

    pub fn video_key(os_build: u32, luid_high: i32, luid_low: u32) -> String {
        format!("{os_build}:{luid_high}:{luid_low}")
    }

    pub fn audio_key(os_build: u32, sample_rate: u32, channels: u16) -> String {
        format!("{os_build}:aac_lc:{sample_rate}:{channels}")
    }
}

/// Ensures Media Foundation is initialized once per process and shut down on drop.
pub struct MfSession;

impl MfSession {
    pub fn startup() -> windows::core::Result<Self> {
        use windows::Win32::Media::MediaFoundation::{
            MFStartup, MFSTARTUP_NOSOCKET, MF_API_VERSION, MF_SDK_VERSION,
        };
        let version = (MF_SDK_VERSION << 16) | MF_API_VERSION;
        unsafe {
            MFStartup(version, MFSTARTUP_NOSOCKET)?;
        }
        Ok(Self)
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        use windows::Win32::Media::MediaFoundation::MFShutdown;
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Packs two `u32` values into the Media Foundation `UINT64` attribute format (`hi << 32 | lo`).
#[inline]
pub const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}
