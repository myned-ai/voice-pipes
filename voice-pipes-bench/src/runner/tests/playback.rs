use super::*;

const MS: fn(u64) -> Duration = Duration::from_millis;

#[test]
fn a_burst_plays_at_real_time() {
    let t0 = Instant::now();
    let mut clock = PlaybackClock::default();
    clock.push(t0, MS(400));
    clock.push(t0 + MS(10), MS(600));
    assert_eq!(clock.played(t0 + MS(250)), MS(250));
    assert_eq!(clock.ends_at(), Some(t0 + MS(1000)));
    assert!(clock.is_playing(t0 + MS(999)));
    assert!(!clock.is_playing(t0 + MS(1000)));
    assert_eq!(clock.played(t0 + MS(5000)), MS(1000));
}

#[test]
fn a_gap_in_delivery_is_not_played_audio() {
    let t0 = Instant::now();
    let mut clock = PlaybackClock::default();
    clock.push(t0, MS(100));
    assert_eq!(clock.played(t0 + MS(300)), MS(100));
    clock.push(t0 + MS(500), MS(100));
    assert_eq!(clock.played(t0 + MS(550)), MS(150));
}

#[test]
fn a_frame_is_measured_without_its_header() {
    use voice_pipes::transport::wire::BinaryHeader;
    let frame = |samples, ends| BinaryHeader::audio_pcm(0, ends, false).encode_with_pcm(samples);
    assert_eq!(
        pcm_frame(&frame(&[0; 320], false)),
        Some((MS(20), false)),
        "320 samples at 16 kHz"
    );
    assert_eq!(pcm_frame(&frame(&[], true)), Some((MS(0), true)));
    assert_eq!(pcm_frame(&[1, 2]), None);
}
