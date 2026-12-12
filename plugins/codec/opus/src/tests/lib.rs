use super::*;

fn sine_wave(sample_rate: u32, count: usize) -> Vec<i16> {
    (0..count)
        .map(|i| {
            let t = i as f32 / sample_rate as f32;
            (f32::sin(2.0 * std::f32::consts::PI * 440.0 * t) * 12_000.0) as i16
        })
        .collect()
}

#[test]
fn round_trip_16khz_24khz_and_48khz_with_chunk_accumulation() {
    let fac = factory();
    assert_eq!(fac.name(), "opus");

    for rate in [16_000u32, 24_000u32, 48_000u32] {
        let cfg = AudioCodecConfig::new(rate)
            .with_bitrate_bps(32_000)
            .with_frame_duration_ms(20)
            .with_dtx(false);
        let mut enc = fac.create_encoder(&cfg).unwrap();
        let mut dec = fac.create_decoder(&cfg).unwrap();

        let frame_len = (rate / 50) as usize; // 20 ms
        let input = sine_wave(rate, frame_len * 2 + frame_len / 2);
        let mut packets = enc.encode(&input[..frame_len / 2]).unwrap();
        assert!(packets.is_empty(), "partial frame should buffer");

        packets.extend(enc.encode(&input[frame_len / 2..]).unwrap());
        assert_eq!(packets.len(), 2);

        packets.extend(enc.flush().unwrap());
        assert_eq!(packets.len(), 3);

        let total_opus_bytes: usize = packets.iter().map(Vec::len).sum();
        let raw_pcm_bytes = frame_len * 3 * 2;
        assert!(
            total_opus_bytes < raw_pcm_bytes / 4,
            "expected strong compression at {rate} Hz: {total_opus_bytes} vs {raw_pcm_bytes}"
        );

        let mut decoded = Vec::new();
        for pkt in &packets {
            let pcm = dec.decode(pkt).unwrap();
            assert_eq!(pcm.len(), frame_len);
            decoded.extend_from_slice(&pcm);
        }
        assert_eq!(decoded.len(), frame_len * 3);
    }
}

#[test]
fn continuous_16khz_stream_has_no_20ms_boundary_crackling() {
    let fac = factory();
    let cfg = AudioCodecConfig::new(16_000)
        .with_bitrate_bps(32_000)
        .with_frame_duration_ms(20)
        .with_dtx(false);
    let mut enc = fac.create_encoder(&cfg).unwrap();
    let mut dec = fac.create_decoder(&cfg).unwrap();

    let input = sine_wave(16_000, 320 * 12);
    let mut decoded = Vec::new();
    for chunk in input.chunks(320) {
        for pkt in enc.encode(chunk).unwrap() {
            decoded.extend_from_slice(&dec.decode(&pkt).unwrap());
        }
    }
    for pkt in enc.flush().unwrap() {
        decoded.extend_from_slice(&dec.decode(&pkt).unwrap());
    }

    let interior = &decoded[640..decoded.len().saturating_sub(640)];
    assert!(interior.len() >= 1600);
    let max_delta = interior
        .windows(2)
        .map(|w| (i32::from(w[1]) - i32::from(w[0])).abs())
        .max()
        .unwrap_or(0);
    assert!(
        max_delta < 3500,
        "detected boundary click/crackle in decoded 16 kHz libopus stream: max_delta={max_delta}"
    );
}

#[test]
fn reset_discards_buffered_pcm_and_bitrate_updates() {
    let fac = factory();
    let cfg = AudioCodecConfig::new(16_000).with_dtx(false);
    let mut enc = fac.create_encoder(&cfg).unwrap();

    let partial = sine_wave(16_000, 100);
    assert!(enc.encode(&partial).unwrap().is_empty());
    enc.reset();
    assert!(enc.flush().unwrap().is_empty());

    enc.set_bitrate(16_000).unwrap();
    let full = sine_wave(16_000, 320);
    let pkts = enc.encode(&full).unwrap();
    assert_eq!(pkts.len(), 1);
}

#[test]
fn conceal_produces_plc_samples_and_invalid_configs_fail() {
    let fac = factory();
    let bad_rate = AudioCodecConfig::new(44_100);
    assert!(matches!(
        fac.create_encoder(&bad_rate),
        Err(CodecError::UnsupportedSampleRate(44_100))
    ));

    let cfg = AudioCodecConfig::new(16_000);
    let mut dec = fac.create_decoder(&cfg).unwrap();
    let plc = dec.conceal(320).unwrap();
    assert_eq!(plc.len(), 320);
}

fn assert_transport_metrics_conformance(
    mut enc: Box<dyn AudioEncoder>,
    mut dec: Box<dyn AudioDecoder>,
    injected_delay: std::time::Duration,
) {
    let input = sine_wave(16_000, 320);
    let t0 = std::time::Instant::now();
    let pkts = enc.encode(&input).unwrap();
    assert_eq!(pkts.len(), 1);
    std::thread::sleep(injected_delay);
    let decoded = dec.decode(&pkts[0]).unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(decoded.len(), 320);
    assert!(
        elapsed >= injected_delay,
        "measured round-trip {elapsed:?} must reflect injected delay {injected_delay:?}"
    );
}

#[test]
fn opus_codec_metrics_conformance() {
    let fac = factory();
    let cfg = AudioCodecConfig::new(16_000).with_dtx(false);
    let enc = fac.create_encoder(&cfg).unwrap();
    let dec = fac.create_decoder(&cfg).unwrap();
    assert_transport_metrics_conformance(enc, dec, std::time::Duration::from_millis(20));
}
