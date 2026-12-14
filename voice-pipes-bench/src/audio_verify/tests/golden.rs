use super::*;
use std::f64::consts::PI;

fn write_test_wav(path: &Path, samples: &[f32], sample_rate: u32) {
    let mut bytes = Vec::with_capacity(44 + samples.len() * 2);
    let data_len = u32::try_from(samples.len() * 2).expect("len");
    let byte_rate = sample_rate * 2;
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
    bytes.extend_from_slice(&16u16.to_le_bytes()); // bits
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("write wav");
}

fn synth_clean_speech_like(sr: u32, dur_s: f64) -> Vec<f32> {
    let n = (dur_s * f64::from(sr)) as usize;
    let mut out = Vec::with_capacity(n);
    let mut phase = 0.0f64;
    for i in 0..n {
        let t = (i as f64) / f64::from(sr);
        let f0 = 180.0 + 35.0 * (2.0 * PI * 1.4 * t).sin();
        phase += 2.0 * PI * f0 / f64::from(sr);
        let env = 0.55 + 0.45 * (2.0 * PI * 3.5 * t).sin();
        let s = 0.22 * env * (phase.sin() + 0.5 * (2.0 * phase).sin() + 0.25 * (3.0 * phase).sin());
        out.push(s as f32);
    }
    out
}

#[tokio::test]
async fn golden_suite_loads_runs_and_verifies_sha256() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cand_wav = tmp.path().join("cand.wav");
    let gold_wav = tmp.path().join("gold.wav");
    let clean = synth_clean_speech_like(24_000, 1.2);
    write_test_wav(&cand_wav, &clean, 24_000);
    write_test_wav(&gold_wav, &clean, 24_000);
    let hash = sha256_file(&gold_wav).expect("hash");

    let manifest_path = tmp.path().join("golden.toml");
    let manifest = format!(
        "name = \"smoke\"\n\n[[case]]\nid = \"clean_match\"\naudio_path = \"cand.wav\"\ngolden_path = \"gold.wav\"\ngolden_sha256 = \"{hash}\"\n"
    );
    std::fs::write(&manifest_path, manifest).expect("write toml");

    let suite = GoldenSuite::load(&manifest_path).expect("load");
    let report = suite.run(tmp.path(), None).await.expect("run");
    assert!(report.passed, "{report}");
    assert_eq!(report.passed_count, 1);
    assert_eq!(report.failed_count, 0);

    // Tampered hash must fail loudly.
    let mut bad_suite = suite.clone();
    bad_suite.cases[0].golden_sha256 = Some("0000".repeat(16));
    assert!(bad_suite.run(tmp.path(), None).await.is_err());
}

#[tokio::test]
async fn approve_golden_accepts_clean_and_rejects_silence() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let clean_wav = tmp.path().join("clean.wav");
    let silent_wav = tmp.path().join("silent.wav");
    let dest = tmp.path().join("approved/ref.wav");

    write_test_wav(&clean_wav, &synth_clean_speech_like(24_000, 1.0), 24_000);
    write_test_wav(&silent_wav, &vec![0.0f32; 24_000], 24_000);

    let verifier = AudioVerifier::default();
    assert!(
        approve_golden(&verifier, &silent_wav, &dest, "bad", None, None)
            .await
            .is_err()
    );
    assert!(!dest.exists());

    let approved = approve_golden(&verifier, &clean_wav, &dest, "good", None, None)
        .await
        .expect("approve clean");
    assert!(dest.exists());
    assert_eq!(approved.sha256.len(), 64);
    assert!(approved.report.passed());
}
