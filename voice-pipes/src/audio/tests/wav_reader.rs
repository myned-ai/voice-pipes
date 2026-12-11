use super::super::wav_writer::write_wav;
use super::*;

#[test]
fn round_trip_read_write() {
    let original = AudioFrame {
        samples: vec![0, 1000, -1000, 5000, -5000],
        sample_rate: 16000,
        channels: 1,
    };

    let dir_scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_scratch.path().join("vp_wav_reader_test");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("roundtrip.wav");

    write_wav(&original, &path).unwrap();
    let loaded = read_wav(&path).unwrap();

    assert_eq!(loaded.samples, original.samples);
    assert_eq!(loaded.sample_rate, 16000);
    assert_eq!(loaded.channels, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The same file decodes the same from memory as from disk, and bytes that
/// are not a WAV are an error, not an empty frame.
#[test]
fn bytes_decode_as_the_file_does() {
    let original = AudioFrame {
        samples: vec![0, 1000, -1000, 5000, -5000],
        sample_rate: 16000,
        channels: 1,
    };
    let scratch = tempfile::tempdir().expect("tempdir");
    let path = scratch.path().join("bytes.wav");
    write_wav(&original, &path).unwrap();

    let from_bytes = read_wav_bytes(&std::fs::read(&path).unwrap()).unwrap();
    let from_file = read_wav(&path).unwrap();
    assert_eq!(from_bytes.samples, from_file.samples);
    assert_eq!(from_bytes.sample_rate, from_file.sample_rate);
    assert_eq!(from_bytes.channels, from_file.channels);

    assert!(read_wav_bytes(b"not a wav at all").is_err());
    assert!(read_wav_bytes(&[]).is_err());
}
