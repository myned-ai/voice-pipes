use super::{
    MAX_TTS_ONLY_CHARS, MAX_TTS_ONLY_IN_FLIGHT, TtsOnlyGate, admit_tts_only,
    sanitize_file_component, speech_stats, store_tts_only_wav,
};

#[test]
fn tts_only_text_over_the_cap_is_refused_before_any_work() {
    let gate = TtsOnlyGate::default();
    assert!(admit_tts_only(&gate, &"a".repeat(MAX_TTS_ONLY_CHARS)).is_ok());
    let error = admit_tts_only(&gate, &"a".repeat(MAX_TTS_ONLY_CHARS + 1)).unwrap_err();
    assert!(error.contains("exceeds"), "{error}");
    // The cap counts characters, not bytes.
    assert!(admit_tts_only(&gate, &"é".repeat(MAX_TTS_ONLY_CHARS)).is_ok());
}

#[test]
fn tts_only_requests_past_the_in_flight_limit_are_refused_until_one_finishes() {
    let gate = TtsOnlyGate::default();
    let mut held: Vec<_> = (0..MAX_TTS_ONLY_IN_FLIGHT)
        .map(|_| admit_tts_only(&gate, "hi").expect("within the limit"))
        .collect();
    let error = admit_tts_only(&gate, "hi").unwrap_err();
    assert!(error.contains("in flight"), "{error}");

    held.pop();
    assert!(admit_tts_only(&gate, "hi").is_ok());
}

#[tokio::test]
async fn tts_only_wav_is_written_and_measured() {
    let dir = tempfile::tempdir().expect("tempdir");
    let nested = dir.path().join("tts").join("session");
    let path = nested.join("req.wav");
    let frame = crate::audio::AudioFrame {
        samples: vec![6000; 16_000],
        sample_rate: 16_000,
        channels: 1,
    };
    let (peak, ratio) = store_tts_only_wav(frame, nested, path.clone())
        .await
        .expect("stored");
    assert_eq!(peak, 6000);
    assert!(ratio > 0.9, "{ratio}");
    assert!(path.metadata().expect("wav exists").len() > 32_000);
}

#[tokio::test]
async fn tts_only_wav_reports_an_unwritable_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let blocker = dir.path().join("not-a-dir");
    std::fs::write(&blocker, b"x").expect("file");
    let frame = crate::audio::AudioFrame {
        samples: vec![0; 160],
        sample_rate: 16_000,
        channels: 1,
    };
    let error = store_tts_only_wav(
        frame,
        blocker.join("sub"),
        blocker.join("sub").join("a.wav"),
    )
    .await
    .unwrap_err();
    assert!(error.contains("create_dir_all"), "{error}");
}

/// The production failure: a "successful" synthesis whose audio is
/// near-silent noise (peak ≈ 280) must read as zero speech, while a
/// normal clip (leading pause, then speech) reads as mostly speech.
#[test]
fn speech_stats_separates_silence_from_speech() {
    let rate = 24_000;
    let silent: Vec<i16> = (0..rate * 2)
        .map(|i| if i % 7 == 0 { 250 } else { -3 })
        .collect();
    let (peak, ratio) = speech_stats(&silent, rate as u32);
    assert!(peak < 300, "{peak}");
    assert_eq!(ratio, 0.0);

    let mut spoken: Vec<i16> = vec![0; rate / 2]; // 0.5 s pause
    spoken.extend((0..rate).map(|i| if i % 2 == 0 { 6000 } else { -6000 })); // 1 s speech
    let (peak, ratio) = speech_stats(&spoken, rate as u32);
    assert_eq!(peak, 6000);
    assert!((ratio - 10.0 / 15.0).abs() < 0.01, "{ratio}");

    assert_eq!(speech_stats(&[], rate as u32), (0, 0.0));
}

#[test]
fn sanitize_blocks_traversal_and_separators() {
    assert_eq!(sanitize_file_component("..\\..\\x"), "x");
    assert_eq!(sanitize_file_component("../../etc/passwd"), "etcpasswd");
    assert_eq!(sanitize_file_component("C:\\evil"), "Cevil");
    assert_eq!(
        sanitize_file_component("req-42_final.v2"),
        "req-42_final.v2"
    );
    assert_eq!(sanitize_file_component("///"), "unnamed");
}
