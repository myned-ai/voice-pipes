use super::*;

#[test]
fn mulaw_silence_roundtrip() {
    // ITU-T G.711 µ-law positive zero is 0xFF.
    assert_eq!(pcm16_to_mulaw_byte(0), 0xFF);
    assert_eq!(mulaw_byte_to_pcm16(0xFF), 0);
    // Negative zero is 0x7F -> decodes to 0.
    assert_eq!(mulaw_byte_to_pcm16(0x7F), 0);
}

#[test]
fn mulaw_sine_wave_high_snr() {
    // 1 kHz sine wave at 8 kHz sample rate (160 samples = 20 ms).
    let original: Vec<i16> = (0..160)
        .map(|i| {
            let phase = 2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 8000.0;
            (phase.sin() * 16_000.0) as i16
        })
        .collect();
    let encoded = pcm16_to_mulaw(&original);
    assert_eq!(encoded.len(), 160);
    let decoded = mulaw_to_pcm16(&encoded);

    let signal_power: f64 = original.iter().map(|&s| (s as f64).powi(2)).sum();
    let noise_power: f64 = original
        .iter()
        .zip(decoded.iter())
        .map(|(&a, &b)| ((a as f64) - (b as f64)).powi(2))
        .sum();
    let snr_db = 10.0 * (signal_power / noise_power.max(1.0)).log10();
    assert!(
        snr_db > 35.0,
        "expected µ-law SNR > 35 dB, got {snr_db:.2} dB"
    );
}

#[test]
fn alaw_sine_wave_high_snr() {
    let original: Vec<i16> = (0..160)
        .map(|i| {
            let phase = 2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 8000.0;
            (phase.sin() * 16_000.0) as i16
        })
        .collect();
    let encoded = pcm16_to_alaw(&original);
    assert_eq!(encoded.len(), 160);
    let decoded = alaw_to_pcm16(&encoded);

    let signal_power: f64 = original.iter().map(|&s| (s as f64).powi(2)).sum();
    let noise_power: f64 = original
        .iter()
        .zip(decoded.iter())
        .map(|(&a, &b)| ((a as f64) - (b as f64)).powi(2))
        .sum();
    let snr_db = 10.0 * (signal_power / noise_power.max(1.0)).log10();
    assert!(
        snr_db > 35.0,
        "expected A-law SNR > 35 dB, got {snr_db:.2} dB"
    );
}

#[test]
fn extrema_do_not_panic_or_overflow() {
    for sample in [i16::MIN, i16::MIN + 1, -1, 0, 1, i16::MAX] {
        let mu = pcm16_to_mulaw_byte(sample);
        let _ = mulaw_byte_to_pcm16(mu);
        let al = pcm16_to_alaw_byte(sample);
        let _ = alaw_byte_to_pcm16(al);
    }
}

// ── Property tests ────────────────────────────────────────────────────

mod properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// One byte in, one sample out, and back: lengths never change.
        #[test]
        fn lengths_are_kept(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            prop_assert_eq!(mulaw_to_pcm16(&bytes).len(), bytes.len());
            prop_assert_eq!(alaw_to_pcm16(&bytes).len(), bytes.len());
            let pcm = mulaw_to_pcm16(&bytes);
            prop_assert_eq!(pcm16_to_mulaw(&pcm).len(), pcm.len());
            prop_assert_eq!(pcm16_to_alaw(&pcm).len(), pcm.len());
        }

        /// A decoded sample is a fixed point: coding it again and decoding
        /// gives the same sample, so a relay never drifts.
        #[test]
        fn decoded_samples_are_fixed_points(byte in any::<u8>()) {
            let mu = mulaw_to_pcm16(&[byte]);
            prop_assert_eq!(mulaw_to_pcm16(&pcm16_to_mulaw(&mu)), mu);
            let a = alaw_to_pcm16(&[byte]);
            prop_assert_eq!(alaw_to_pcm16(&pcm16_to_alaw(&a)), a);
        }

        /// Companding keeps order: a louder sample never decodes quieter.
        #[test]
        fn companding_keeps_order(first in any::<i16>(), second in any::<i16>()) {
            let (low, high) = if first <= second { (first, second) } else { (second, first) };
            let mu = mulaw_to_pcm16(&pcm16_to_mulaw(&[low, high]));
            prop_assert!(mu.first() <= mu.get(1), "mu-law {low} -> {:?}, {high} -> {:?}", mu.first(), mu.get(1));
            let a = alaw_to_pcm16(&pcm16_to_alaw(&[low, high]));
            prop_assert!(a.first() <= a.get(1), "A-law {low} -> {:?}, {high} -> {:?}", a.first(), a.get(1));
        }

        /// The coding error stays inside the segment's step: at most one
        /// part in sixteen of the sample plus the smallest step, apart
        /// from the clipped top of the range.
        #[test]
        fn the_coding_error_is_bounded(sample in -32_000i16..=32_000) {
            let allowed = i32::from(sample).abs() / 16 + 40;
            let mu = mulaw_to_pcm16(&pcm16_to_mulaw(&[sample]));
            let mu = i32::from(mu.first().copied().unwrap_or_default());
            prop_assert!((mu - i32::from(sample)).abs() <= allowed, "mu-law {sample} -> {mu}");
            let a = alaw_to_pcm16(&pcm16_to_alaw(&[sample]));
            let a = i32::from(a.first().copied().unwrap_or_default());
            prop_assert!((a - i32::from(sample)).abs() <= allowed, "A-law {sample} -> {a}");
        }
    }
}
