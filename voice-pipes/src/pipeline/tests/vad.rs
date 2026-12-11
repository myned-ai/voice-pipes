use super::chunk_rms_i16;

#[test]
fn chunk_rms_distinguishes_mic_noise_floor_from_speech() {
    assert_eq!(chunk_rms_i16(&[]), 0.0);
    // -65.8 dBFS mic self-noise (~17 i16 amplitude) is well below the 60.0 onset floor.
    assert!(chunk_rms_i16(&[17i16; 320]) < 60.0);
    // Soft speech (-35 dBFS, ~580 i16) is well above the 60.0 onset floor.
    assert!(chunk_rms_i16(&[580i16; 320]) > 60.0);
}
