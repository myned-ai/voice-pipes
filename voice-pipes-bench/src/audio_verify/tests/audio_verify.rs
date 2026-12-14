use super::*;

fn synthetic_voiced_speech(sr: u32, secs: f64) -> Vec<f32> {
    let n = (f64::from(sr) * secs) as usize;
    let mut out = Vec::with_capacity(n);
    let mut phase = 0.0_f64;
    for i in 0..n {
        let t = (i as f64) / f64::from(sr);
        // Smooth pitch modulation 180..240 Hz (expressive intonation) + 4 Hz syllable envelope.
        let f0 = 210.0 + 30.0 * (std::f64::consts::TAU * 1.2 * t).sin();
        phase += std::f64::consts::TAU * f0 / f64::from(sr);
        let env = 0.15 + 0.25 * (0.5 + 0.5 * (std::f64::consts::TAU * 4.0 * t).sin());
        let harmonic = 0.6 * phase.sin() + 0.3 * (2.0 * phase).sin() + 0.1 * (3.0 * phase).sin();
        out.push((env * harmonic) as f32);
    }
    out
}

#[test]
fn clean_voiced_signal_passes_and_reports_intonation_and_dynamics() {
    let sr = 24_000;
    let sig = synthetic_voiced_speech(sr, 2.0);
    let rep = AudioVerifier::default().verify_samples(&sig, sr, None, Some((&sig, sr)));
    assert!(rep.passed(), "{rep}");
    assert!(rep.acoustics.hnr_db > 15.0, "HNR={}", rep.acoustics.hnr_db);
    assert_eq!(rep.acoustics.crackle.crackle_count, 0);
    assert!(
        rep.intonation
            .median_f0_hz
            .is_some_and(|f0| (170.0..=250.0).contains(&f0)),
        "{:?}",
        rep.intonation.median_f0_hz
    );
    assert!(rep.intonation.f0_std_semitones > 1.0);
    assert!(rep.golden.as_ref().unwrap().mcd_db < 0.01);
    assert!(rep.golden.as_ref().unwrap().mel_cosine_similarity > 0.999);
}

#[test]
fn crackle_detector_catches_chunk_boundary_pops() {
    let sr = 24_000;
    let mut sig = synthetic_voiced_speech(sr, 1.0);
    // Inject a sharp digital pop right at 80 ms (1920 samples = Mimi frame seam).
    sig[1920] = 0.95;
    sig[1921] = -0.95;
    let rep = AudioVerifier::default().verify_samples(&sig, sr, None, None);
    assert!(!rep.passed(), "boundary crackle must fail verification");
    assert!(rep.acoustics.crackle.crackle_count >= 1);
    assert!(rep.acoustics.crackle.boundary_crackle_count >= 1);
}

#[test]
fn noise_and_silence_are_rejected_immediately() {
    let sr = 24_000;
    let silence = vec![0.0_f32; 24_000];
    assert!(
        !AudioVerifier::default()
            .verify_samples(&silence, sr, None, None)
            .passed()
    );

    // Deterministic pseudo-white noise (screech/static stand-in).
    let mut state = 0x1234_5678_9ABC_DEF0_u64;
    let noise: Vec<f32> = (0..24_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 40) as f32 / (1u32 << 24) as f32) * 0.8 - 0.4
        })
        .collect();
    let rep = AudioVerifier::default().verify_samples(&noise, sr, None, None);
    assert!(!rep.passed(), "white noise must fail verification");
    assert!(rep.acoustics.spectral_flatness > 0.5);
}

#[test]
fn pronunciation_alignment_reports_missing_and_substituted_words() {
    let p = align_pronunciation(
        "Hello! Welcome to Voice Pipes running natively in pure Rust.",
        "hello welcome to voice pipes running in clean rust",
    );
    assert_eq!(p.missing_words, vec!["natively"]);
    assert_eq!(p.substituted_words, vec![("pure".into(), "clean".into())]);
    assert_eq!(p.matched_words, 8);
}

#[tokio::test]
async fn inspect_pocket_candle_alba_wav_if_present() {
    let wav = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("target/pocket_candle_alba.wav");
    if !wav.exists() {
        return;
    }
    let rep = AudioVerifier::default()
        .verify_wav(&wav, None, None, None)
        .await
        .expect("verify pocket_candle_alba.wav");
    println!("\n=== AudioVerifier report for pocket_candle_alba.wav ===\n{rep}");
    assert!(rep.passed(), "{rep}");
}
