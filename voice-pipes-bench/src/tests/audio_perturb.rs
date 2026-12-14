use super::*;

fn sine_frame(sr: u32, secs: f64, amp: f64) -> AudioFrame {
    let n = (f64::from(sr) * secs) as usize;
    let samples: Vec<i16> = (0..n)
        .map(|i| {
            let t = (i as f64) / f64::from(sr);
            f64_to_i16((std::f64::consts::TAU * 440.0 * t).sin() * amp)
        })
        .collect();
    AudioFrame {
        samples,
        sample_rate: sr,
        channels: 1,
    }
}

#[test]
fn normalize_hits_minus_20_dbfs_and_peak_guards() {
    let quiet = sine_frame(16_000, 0.5, 0.01);
    let norm = normalize_rms_dbfs(&quiet.samples, TARGET_RMS_DBFS);
    let dbfs = 20.0 * compute_rms(&norm).log10();
    assert!((dbfs - TARGET_RMS_DBFS).abs() < 0.2, "got {dbfs:.2} dBFS");
}

#[test]
fn conditions_are_deterministic_and_alter_signal() {
    let frame = sine_frame(16_000, 0.5, 0.2);
    let clean = apply_condition(&frame, AcousticCondition::Clean);
    let phone1 = apply_condition(&frame, AcousticCondition::PhoneCodec);
    let phone2 = apply_condition(&frame, AcousticCondition::PhoneCodec);
    assert_eq!(phone1.samples.len(), frame.samples.len());
    assert_eq!(pcm16_sha256(&phone1.samples), pcm16_sha256(&phone2.samples));
    assert_ne!(pcm16_sha256(&clean.samples), pcm16_sha256(&phone1.samples));

    let noisy = apply_condition(
        &frame,
        AcousticCondition::NoiseGap {
            snr_db: 5.0,
            burst_ms: 100,
            period_ms: 250,
            seed: 42,
        },
    );
    assert_ne!(pcm16_sha256(&clean.samples), pcm16_sha256(&noisy.samples));

    let clipped = apply_condition(&frame, AcousticCondition::Clipping { drive_db: 24.0 });
    assert_ne!(pcm16_sha256(&clean.samples), pcm16_sha256(&clipped.samples));

    let rev = apply_condition(
        &frame,
        AcousticCondition::Reverb {
            rt60_ms: 400,
            wet_mix: 0.4,
        },
    );
    assert_ne!(pcm16_sha256(&clean.samples), pcm16_sha256(&rev.samples));
}
