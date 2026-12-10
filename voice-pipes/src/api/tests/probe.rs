use super::*;

/// A ratio over nothing is missing. `0` would read as instant synthesis
/// (`rtf`) or as a recogniser that never finished (`rtfx`).
#[test]
fn a_ratio_without_a_denominator_is_missing_not_zero() {
    assert_eq!(ratio(250.0, 1000.0), Some(0.25));
    assert_eq!(ratio(250.0, 0.0), None);
    assert_eq!(ratio(0.0, 0.0), None);
    assert_eq!(ratio(0.0, 1000.0), Some(0.0));

    let json = serde_json::to_value(TtsProbeResponse {
        provider: "p".into(),
        chars: 2,
        audio_duration_ms: 0,
        synthesis_ms: 40.0,
        rtf: ratio(40.0, 0.0),
        sample_rate: 16_000,
        audio_file: None,
    })
    .unwrap();
    assert!(json["rtf"].is_null(), "{json}");
}

#[test]
fn a_transcript_of_punctuation_counts_as_empty() {
    // The exact shape a recogniser returns when it was handed speech and
    // found no words in it.
    for t in ["..", "", "   ", "...", "?!", "—"] {
        assert!(is_empty_transcript(t), "{t:?} should count as empty");
    }
    for t in ["hello", "42", "o, how are you?"] {
        assert!(!is_empty_transcript(t), "{t:?} should not count as empty");
    }
}

#[test]
fn silence_before_speech_is_not_counted_as_lost_speech() {
    // The false alarm this replaced: a recording with a second of quiet
    // before the speaker began was reported as "900 ms cut from the
    // front of the utterance -- enough to lose the first word", because
    // the probe counted dropped audio rather than dropped speech. Here,
    // fifty frames of room tone precede an utterance and none of it is
    // speech.
    let mut rms = vec![0.002; 50];
    rms.extend(vec![0.2; 40]);
    assert_eq!(speech_frames_dropped(&rms, 0, 50, 90), 0);
}

#[test]
fn speech_dropped_before_the_onset_is_counted() {
    // The detector fired late: twelve frames of the word's quiet start
    // were dropped before forwarding began.
    let mut rms = vec![0.002; 30];
    rms.extend(vec![0.05; 12]); // "the", unstressed but plainly speech
    rms.extend(vec![0.3; 40]); // what the detector caught
    assert_eq!(speech_frames_dropped(&rms, 0, 42, 82), 12);
}

#[test]
fn a_hot_microphone_s_room_tone_is_not_speech() {
    // Room tone that clears the absolute floor but is a small fraction of
    // the utterance's level is still room tone.
    let mut rms = vec![0.015; 30];
    rms.extend(vec![0.4; 40]);
    assert_eq!(speech_frames_dropped(&rms, 0, 30, 70), 0);
}

#[test]
fn forwarded_audio_is_located_exactly_in_the_input() {
    let frame = 320;
    let mut input = vec![0i16; frame * 10];
    for (i, s) in input[frame * 6..frame * 7].iter_mut().enumerate() {
        *s = i as i16 + 1;
    }
    let run = vec![input[frame * 6..frame * 7].to_vec()];
    assert_eq!(locate(&input, frame, &run, 0), Some(6));
    assert_eq!(
        locate(&input, frame, &run, 7),
        None,
        "search must honour `from`"
    );
}

#[test]
fn pre_roll_over_digital_silence_is_not_placed_at_the_start() {
    // Twenty silent frames, then speech from frame 20. The filter forwards
    // five frames of pre-roll (all zeros) and then the speech. Matching the
    // first chunk alone finds a zero frame at 0; the run occurs only at 15.
    let frame = 320;
    let mut input = vec![0i16; frame * 30];
    for s in &mut input[frame * 20..] {
        *s = 1000;
    }
    let run: Vec<Vec<i16>> = (15..25)
        .map(|f| input[f * frame..(f + 1) * frame].to_vec())
        .collect();
    assert_eq!(locate(&input, frame, &run, 0), Some(15));
}

#[test]
fn only_files_the_tts_probe_writes_can_be_fetched() {
    // The route reads from the tap store, which also holds captures; the
    // name must be exactly the shape the probe produces.
    let ok = format!("probe-tts-{}.wav", uuid::Uuid::new_v4());
    assert!(is_probe_audio_name(&ok));
    for bad in [
        "probe-tts-.wav",
        "probe-tts-not-a-uuid.wav",
        "session_audio.wav",
        "../probe-tts-00000000-0000-0000-0000-000000000000.wav",
        "probe-tts-00000000-0000-0000-0000-000000000000.wav.txt",
        "probe-tts-00000000-0000-0000-0000-000000000000",
    ] {
        assert!(!is_probe_audio_name(bad), "{bad:?} must not be servable");
    }
}

#[test]
fn fixture_names_cannot_escape_the_fixture_directory() {
    // The name builds a filesystem path from caller input.
    for bad in [
        "../secret",
        "a/b",
        "a\\b",
        "..",
        "",
        "with space",
        "semi;colon",
    ] {
        assert!(
            fixture_path(bad).is_err(),
            "{bad:?} should be rejected as a fixture name"
        );
    }
}

/// Writing one probe recording past the limit leaves the limit, and the
/// recording that goes is the oldest; other files in the store stay.
#[tokio::test]
async fn probe_recordings_are_kept_to_the_newest_few() {
    let dir_scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_scratch
        .path()
        .join(format!("vp-probe-prune-{}", uuid::Uuid::new_v4()));
    let store = crate::audit::store::LocalFsAuditStore::new(dir.clone());
    let mut names = Vec::new();
    for _ in 0..4 {
        let name = format!("{PROBE_AUDIO_PREFIX}{}.wav", uuid::Uuid::new_v4());
        crate::audit::store::AuditStore::put(&store, &name, b"RIFF")
            .await
            .unwrap();
        names.push(name);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    crate::audit::store::AuditStore::put(&store, "a-capture.wav", b"RIFF")
        .await
        .unwrap();

    prune_probe_audio(&store, 3).await;

    let left: Vec<String> = crate::audit::store::AuditStore::list(&store, "")
        .await
        .unwrap()
        .into_iter()
        .map(|b| b.key)
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!left.contains(&names[0]), "the oldest stayed: {left:?}");
    for kept in &names[1..] {
        assert!(left.contains(kept), "{kept} went: {left:?}");
    }
    assert!(left.contains(&"a-capture.wav".to_string()), "{left:?}");
}

/// A WAV sent as the request body is decoded from memory, and what cannot
/// be audio is refused with the status that says why.
#[tokio::test]
async fn a_probe_decodes_the_request_body_and_refuses_what_is_not_audio() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let path = scratch.path().join("body.wav");
    let frame = crate::audio::AudioFrame {
        samples: vec![100, -200, 300, -400],
        sample_rate: 16_000,
        channels: 1,
    };
    crate::audio::wav_writer::write_wav(&frame, &path).unwrap();
    let no_fixture = AudioInput { fixture: None };

    let body = Bytes::from(std::fs::read(&path).unwrap());
    let (samples, sample_rate) = load_audio(&no_fixture, &body).await.unwrap();
    assert_eq!(samples, frame.samples);
    assert_eq!(sample_rate, 16_000);

    let status = |result: Result<(Vec<i16>, u32), ProbeError>| result.unwrap_err().0;
    assert_eq!(
        status(load_audio(&no_fixture, &Bytes::new()).await),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(load_audio(&no_fixture, &Bytes::from_static(b"not a wav")).await),
        StatusCode::BAD_REQUEST
    );
    let too_big = Bytes::from(vec![0u8; MAX_AUDIO_BYTES + 1]);
    assert_eq!(
        status(load_audio(&no_fixture, &too_big).await),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
