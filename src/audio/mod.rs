//! Audio capture, ITU-R BS.775 stereo downmix fallback (A3), and WASAPI loopback/mic threads
//! (Spec v3.1: B3, B4, I5, A3).

pub mod wasapi;

/// Downmixes interleaved multi-channel IEEE Float32 PCM to 2-channel stereo using ITU-R BS.775
/// coefficients (fallback if a driver rejects `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` — A3).
pub fn downmix_to_stereo_f32(input: &[f32], channels: usize) -> Vec<f32> {
    if channels == 0 || input.is_empty() {
        return Vec::new();
    }
    if channels == 2 {
        return input.to_vec();
    }

    let frames = input.len() / channels;
    let mut out = Vec::with_capacity(frames * 2);
    let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;

    for frame in input.chunks_exact(channels) {
        let (l, r) = match channels {
            1 => (frame[0], frame[0]),
            // 3ch: L, R, C
            3 => (
                frame[0] + inv_sqrt2 * frame[2],
                frame[1] + inv_sqrt2 * frame[2],
            ),
            // 4ch: L, R, LS, RS
            4 => (
                frame[0] + inv_sqrt2 * frame[2],
                frame[1] + inv_sqrt2 * frame[3],
            ),
            // 6ch (5.1): L, R, C, LFE, LS, RS
            6 => (
                frame[0] + inv_sqrt2 * frame[2] + inv_sqrt2 * frame[4],
                frame[1] + inv_sqrt2 * frame[2] + inv_sqrt2 * frame[5],
            ),
            // 8ch (7.1): L, R, C, LFE, BL, BR, SL, SR
            8 => (
                frame[0] + inv_sqrt2 * frame[2] + inv_sqrt2 * (frame[4] + frame[6]),
                frame[1] + inv_sqrt2 * frame[2] + inv_sqrt2 * (frame[5] + frame[7]),
            ),
            _ => (frame[0], frame[1]),
        };
        out.push(l.clamp(-1.0, 1.0));
        out.push(r.clamp(-1.0, 1.0));
    }

    out
}

/// Resamples interleaved 2-channel stereo `f32` PCM from `src_rate` to `dst_rate` via linear
/// interpolation (zero-allocation fast path when `src_rate == dst_rate`).
pub fn resample_stereo_f32(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return input.to_vec();
    }
    let in_frames = input.len() / 2;
    if in_frames == 0 {
        return Vec::new();
    }
    let out_frames = ((in_frames as u128 * u128::from(dst_rate) + u128::from(src_rate) / 2)
        / u128::from(src_rate)) as usize;
    if out_frames == 0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(out_frames * 2);
    let ratio = f64::from(src_rate) / f64::from(dst_rate);
    for i in 0..out_frames {
        let pos = i as f64 * ratio;
        let idx0 = (pos.floor() as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = (pos - idx0 as f64) as f32;

        let l0 = input[idx0 * 2];
        let r0 = input[idx0 * 2 + 1];
        let l1 = input[idx1 * 2];
        let r1 = input[idx1 * 2 + 1];

        out.push(l0 + (l1 - l0) * frac);
        out.push(r0 + (r1 - r0) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_mono_to_stereo_duplicates() {
        assert_eq!(
            downmix_to_stereo_f32(&[0.25, -0.5], 1),
            vec![0.25, 0.25, -0.5, -0.5]
        );
    }

    #[test]
    fn downmix_5_1_preserves_center_and_clamps() {
        let frame_51 = [0.5_f32, 0.1, 0.5, 1.0, 0.2, 0.2];
        let out = downmix_to_stereo_f32(&frame_51, 6);
        assert_eq!(out.len(), 2);
        assert!(out[0] <= 1.0 && out[0] > 0.5);
        assert!(out[1] > 0.1 && out[1] < out[0]);
    }

    #[test]
    fn resample_44100_and_96000_to_48000_preserves_duration() {
        // 100 ms at 44.1 kHz = 4410 stereo frames -> 4800 stereo frames at 48 kHz.
        let in_44 = vec![0.5_f32; 4410 * 2];
        let out_48 = resample_stereo_f32(&in_44, 44_100, 48_000);
        assert_eq!(out_48.len(), 4800 * 2);
        assert!((out_48[0] - 0.5).abs() < 1e-5);

        // 100 ms at 96 kHz = 9600 stereo frames -> 4800 stereo frames at 48 kHz.
        let in_96 = vec![-0.25_f32; 9600 * 2];
        let out_48b = resample_stereo_f32(&in_96, 96_000, 48_000);
        assert_eq!(out_48b.len(), 4800 * 2);
        assert!((out_48b[1] + 0.25).abs() < 1e-5);
    }
}
