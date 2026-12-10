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
