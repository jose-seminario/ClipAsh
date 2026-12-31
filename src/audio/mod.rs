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
}
