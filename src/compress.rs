//! Optional squad helper: compress a saved clip to fit under Discord's 10 MB free upload limit
//! using `ffmpeg` if installed on the user's machine.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Target ceiling leaving headroom for MP4 container overhead (< 10 MiB Discord limit).
const TARGET_SIZE_BITS: f64 = 9.3 * 1024.0 * 1024.0 * 8.0;
const AUDIO_BITRATE_BPS: f64 = 96_000.0;

/// Compresses `input_mp4` to `<stem>_discord.mp4` targeting < 10 MB.
pub fn compress_for_discord(input_mp4: &Path) -> Result<PathBuf, String> {
    if !input_mp4.exists() {
        return Err("No hay ningún clip guardado todavía.".to_string());
    }

    let probe = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(input_mp4)
        .output()
        .map_err(|e| format!("ffprobe no disponible: {e}"))?;
    if !probe.status.success() {
        return Err("ffprobe falló al leer la duración del clip.".to_string());
    }
    let dur_secs: f64 = String::from_utf8_lossy(&probe.stdout)
        .trim()
        .parse()
        .map_err(|_| "Duración de clip inválida.".to_string())?;
    if dur_secs <= 0.1 {
        return Err("El clip es demasiado corto para comprimir.".to_string());
    }

    let video_bps = compute_target_video_bps(dur_secs);
    let stem = input_mp4
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "clip".to_string());
    let out_path = input_mp4.with_file_name(format!("{stem}_discord.mp4"));
    let v_kbps = format!("{}k", (video_bps / 1000.0).max(200.0) as u32);
    let max_kbps = format!("{}k", ((video_bps * 1.25) / 1000.0).max(250.0) as u32);
    let buf_kbps = format!("{}k", ((video_bps * 2.0) / 1000.0).max(400.0) as u32);

    let status = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(input_mp4)
        .args(["-c:v", "libx264", "-preset", "veryfast"])
        .args([
            "-b:v", &v_kbps, "-maxrate", &max_kbps, "-bufsize", &buf_kbps,
        ])
        .args(["-pix_fmt", "yuv420p", "-movflags", "+faststart"])
        .args(["-c:a", "aac", "-b:a", "96k"])
        .arg(&out_path)
        .status()
        .map_err(|e| format!("ffmpeg no disponible: {e}"))?;

    if !status.success() {
        return Err("ffmpeg falló al comprimir el clip.".to_string());
    }
    Ok(out_path)
}

/// Computes the target video bitrate (bps) leaving margin for audio and container overhead.
pub fn compute_target_video_bps(duration_secs: f64) -> f64 {
    let total_bps = TARGET_SIZE_BITS / duration_secs.max(1.0);
    (total_bps - AUDIO_BITRATE_BPS).max(200_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_bitrate_fits_30s_under_10mb() {
        let bps = compute_target_video_bps(30.0);
        let total_mb = ((bps + AUDIO_BITRATE_BPS) * 30.0 / 8.0) / (1024.0 * 1024.0);
        assert!(total_mb < 9.5, "total_mb={total_mb}");
        assert!(bps > 2_000_000.0, "bps={bps}");
    }
}
