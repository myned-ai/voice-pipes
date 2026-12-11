use super::*;

/// Deterministic 8 s pure-sine input, reproducible bit-for-bit in Python
/// (float64 math cast to f32) so the reference below is exact.
fn deterministic_audio() -> Vec<f32> {
    (0..WINDOW_SAMPLES)
        .map(|n| {
            let t = n as f64 / SAMPLE_RATE as f64;
            let v = 0.3 * (2.0 * std::f64::consts::PI * 180.0 * t).sin()
                + 0.2 * (2.0 * std::f64::consts::PI * 450.0 * t).sin()
                + 0.1 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin();
            v.clamp(-1.0, 1.0) as f32
        })
        .collect()
}

#[test]
fn matches_whisper_feature_extractor_reference() {
    // Pipecat v1.18.0 compute_whisper_log_mel_features with do_normalize=True.
    // If this fails, the mel front-end diverged from what the model expects
    // and Smart Turn predictions will be garbage — do NOT loosen blindly.
    let feat = log_mel_features(&deterministic_audio());
    assert_eq!(feat.len(), N_MELS * N_FRAMES);
    let at = |m: usize, fr: usize| feat[m * N_FRAMES + fr];
    // (mel_bin, frame) -> expected
    let refs = [
        (0usize, 0usize, 1.42763f32),
        (0, 1, 0.87144),
        (1, 0, 1.46095),
        (10, 100, 1.39463),
        (40, 400, -0.40936),
        (79, 799, -0.27769),
        (79, 700, -0.40936),
    ];
    for (m, fr, want) in refs {
        let got = at(m, fr);
        assert!(
            (got - want).abs() < 0.02,
            "mel[{m}][{fr}] = {got:.5}, expected {want:.5} (Whisper reference)"
        );
    }
    let min = feat.iter().copied().fold(f32::INFINITY, f32::min);
    let max = feat.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mean = feat.iter().sum::<f32>() / feat.len() as f32;
    assert!((min - -0.40936).abs() < 0.02, "min {min:.5}");
    assert!((max - 1.59064).abs() < 0.02, "max {max:.5}");
    assert!((mean - 0.00555).abs() < 0.02, "mean {mean:.5}");
}

#[test]
fn short_input_is_left_padded_before_normalisation() {
    // Reference values for a DC step in the last half second of the window.
    let feat = log_mel_features(&vec![0.01f32; SAMPLE_RATE / 2]);
    assert_eq!(feat.len(), N_MELS * N_FRAMES);
    assert!(feat.iter().all(|v| v.is_finite()));
    assert!((feat[0] - 1.30303).abs() < 0.02);
    assert!((feat[N_FRAMES - 1] - 1.89107).abs() < 0.02);
}
