use super::*;
use std::collections::HashSet;
use voice_pipes::audio::AudioFrame;
use voice_pipes::audio::wav_writer::write_wav;
use voice_pipes::stt::{
    AudioChunk, RecognitionRequest, SttCapability, SttError, TranscriptionResult,
};

#[test]
fn wer_identical_is_zero() {
    assert_eq!(compute_wer("hello world", "hello world"), 0.0);
}

#[test]
fn wer_one_substitution() {
    // ref=2 words, 1 substitution -> 0.5
    assert!((compute_wer("hello world", "hello there") - 0.5).abs() < 1e-9);
}

#[test]
fn wer_case_insensitive() {
    assert_eq!(compute_wer("Hello World", "hello world"), 0.0);
}

#[test]
fn wer_strips_punctuation_and_normalizes_contractions_and_digits() {
    assert_eq!(compute_wer("Hello, world!", "hello world"), 0.0);
    assert_eq!(
        compute_wer("I don't know; it's fine.", "I do not know it is fine"),
        0.0
    );
    assert_eq!(
        compute_wer("Your order is 4 8 2.", "your order is four eight two"),
        0.0
    );
    assert_eq!(compute_wer("Hello there", "uh hello um there"), 0.0);
}

#[test]
fn wer_empty_ref_with_hyp_is_one() {
    assert_eq!(compute_wer("", "anything"), 1.0);
    assert_eq!(compute_wer("", ""), 0.0);
}

#[test]
fn wer_full_substitution() {
    assert!((compute_wer("a b c", "x y z") - 1.0).abs() < 1e-9);
}

#[test]
fn cer_one_char_substitution() {
    // 5 chars, 1 sub -> 0.2
    assert!((compute_cer("hello", "jello") - 0.2).abs() < 1e-9);
}

#[test]
fn cer_handles_empty() {
    assert_eq!(compute_cer("", ""), 0.0);
    assert_eq!(compute_cer("", "x"), 1.0);
}

/// A canned STT that returns a fixed transcript regardless of input
/// audio -- sufficient for exercising the round-trip plumbing.
struct CannedStt {
    transcript: String,
}

#[async_trait]
impl SttProvider for CannedStt {
    async fn transcribe(&self, _audio: &AudioFrame) -> Result<TranscriptionResult, SttError> {
        Ok(TranscriptionResult::new(self.transcript.clone(), true)
            .with_confidence(Some(1.0))
            .with_language(Some("en".into()))
            .with_is_end_of_turn(Some(true))
            .with_speech_started(true))
    }

    async fn transcribe_stream(
        &self,
        _request: RecognitionRequest,
        _audio_rx: tokio::sync::mpsc::Receiver<AudioChunk>,
        _tx: tokio::sync::mpsc::Sender<TranscriptionResult>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(), SttError> {
        unimplemented!("canned stt streaming")
    }

    fn expected_sample_rate(&self) -> u32 {
        16_000
    }

    fn name(&self) -> &'static str {
        "canned"
    }

    fn capabilities(&self) -> HashSet<SttCapability> {
        HashSet::new()
    }
}

#[tokio::test]
async fn round_trip_scorer_reads_wav_and_scores() {
    let dir = std::env::temp_dir().join("vp_scoring_test");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sample.wav");
    let frame = AudioFrame {
        samples: vec![0i16; 1600],
        sample_rate: 16_000,
        channels: 1,
    };
    write_wav(&frame, &path).unwrap();

    let stt: Arc<dyn SttProvider> = Arc::new(CannedStt {
        transcript: "hello there".into(),
    });
    let scorer = SttRoundTripScorer::new(stt);
    let score = scorer.score("hello world", &path).await.unwrap();

    assert_eq!(score.transcript, "hello there");
    // 2 ref words, 1 substitution -> WER = 0.5
    assert!((score.wer - 0.5).abs() < 1e-9);
    // CER comparing "hello world" vs "hello there" -- non-zero.
    assert!(score.cer > 0.0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn round_trip_scorer_propagates_stt_error() {
    struct FailingStt;
    #[async_trait]
    impl SttProvider for FailingStt {
        async fn transcribe(&self, _audio: &AudioFrame) -> Result<TranscriptionResult, SttError> {
            Err(SttError::InferenceFailed("boom".into()))
        }
        async fn transcribe_stream(
            &self,
            _r: RecognitionRequest,
            _rx: tokio::sync::mpsc::Receiver<AudioChunk>,
            _tx: tokio::sync::mpsc::Sender<TranscriptionResult>,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> Result<(), SttError> {
            unimplemented!()
        }
        fn expected_sample_rate(&self) -> u32 {
            16_000
        }
        fn name(&self) -> &'static str {
            "failing"
        }
        fn capabilities(&self) -> HashSet<SttCapability> {
            HashSet::new()
        }
    }

    let dir = std::env::temp_dir().join("vp_scoring_err_test");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sample.wav");
    let frame = AudioFrame {
        samples: vec![0i16; 1600],
        sample_rate: 16_000,
        channels: 1,
    };
    write_wav(&frame, &path).unwrap();

    let scorer = SttRoundTripScorer::new(Arc::new(FailingStt));
    let err = scorer.score("hello", &path).await.unwrap_err();
    assert!(err.to_string().contains("stt round-trip failed"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scorer_registry_disambiguates_duplicate_names_and_selects_subset() {
    struct DummyScorer(&'static str);
    #[async_trait]
    impl TtsScorer for DummyScorer {
        fn name(&self) -> &str {
            self.0
        }
        async fn score(&self, _expected: &str, _audio_path: &Path) -> anyhow::Result<TtsScore> {
            Ok(TtsScore {
                wer: 0.0,
                cer: 0.0,
                transcript: String::new(),
                diff: Vec::new(),
            })
        }
    }

    let mut reg = ScorerRegistry::new();
    assert!(reg.is_empty());
    assert_eq!(
        reg.insert("parakeet", Arc::new(DummyScorer("parakeet"))),
        "parakeet"
    );
    assert_eq!(
        reg.insert("parakeet", Arc::new(DummyScorer("parakeet"))),
        "parakeet#2"
    );
    assert_eq!(
        reg.insert("moonshine", Arc::new(DummyScorer("moonshine"))),
        "moonshine"
    );

    assert_eq!(
        reg.names(),
        vec![
            "moonshine".to_string(),
            "parakeet".to_string(),
            "parakeet#2".to_string()
        ]
    );
    let subset = reg.select(Some(&["moonshine".into(), "missing".into()]));
    assert_eq!(subset.len(), 1);
    assert_eq!(subset[0].0, "moonshine");
}

#[test]
fn consensus_from_judges_computes_median_and_ignores_non_finite() {
    let mut scores = BTreeMap::new();
    assert!(consensus_from_judges(&scores).is_none());

    scores.insert(
        "a".into(),
        JudgeScore {
            wer: 0.1,
            cer: 0.05,
            transcript: "a".into(),
            diff: Vec::new(),
        },
    );
    scores.insert(
        "b".into(),
        JudgeScore {
            wer: 0.5,
            cer: 0.25,
            transcript: "b".into(),
            diff: Vec::new(),
        },
    );
    let (w2, c2) = consensus_from_judges(&scores).unwrap();
    assert!((w2 - 0.3).abs() < 1e-9);
    assert!((c2 - 0.15).abs() < 1e-9);

    scores.insert(
        "c".into(),
        JudgeScore {
            wer: 0.2,
            cer: 0.10,
            transcript: "c".into(),
            diff: Vec::new(),
        },
    );
    let (w3, c3) = consensus_from_judges(&scores).unwrap();
    assert!((w3 - 0.2).abs() < 1e-9);
    assert!((c3 - 0.10).abs() < 1e-9);

    assert!((median_f64(&[f64::NAN, 0.4, f64::INFINITY, 0.2]).unwrap() - 0.3).abs() < 1e-9);
    assert_eq!(median_f64(&[f64::NAN]), None);
}

#[test]
fn wer_normalizes_uk_us_spellings_and_european_ligatures() {
    assert_eq!(
        compute_wer(
            "recognise the colour of the behaviour",
            "recognize the color of the behavior"
        ),
        0.0
    );
    assert_eq!(compute_wer("Straße und cœur", "Strasse und coeur"), 0.0);
}

#[test]
fn wer_normalizes_spoken_cardinals_and_digit_spacing() {
    assert_eq!(
        compute_wer(
            "Your order number is 4 8 2 1 9 7.",
            "Your order number is 482197."
        ),
        0.0
    );
    assert_eq!(
        compute_wer(
            "Your order number is 4 8 2 1 9 7.",
            "Your order number is four eight two one nine seven."
        ),
        0.0
    );
    assert_eq!(compute_wer("100 dollars", "one hundred dollars"), 0.0);
    assert_eq!(compute_wer("100 dollars", "a hundred dollars"), 0.0);
    assert_eq!(compute_wer("100 dollars", "hundred dollars"), 0.0);
    assert_eq!(
        compute_wer(
            "250 euros in 2026",
            "two hundred and fifty euros in twenty twenty six"
        ),
        0.0
    );
}

#[test]
fn word_diff_matches_normalized_wer_equivalences() {
    let same = compute_word_diff(
        "recognise 100 orders: 4 8 2 1 9 7",
        "recognize one hundred orders 482197",
    );
    assert!(same.iter().all(|t| t.kind == DiffKind::Same));

    let changed = compute_word_diff("Done well, the user forgets.", "the user really forgets");
    let dels: Vec<&str> = changed
        .iter()
        .filter(|t| t.kind == DiffKind::Del)
        .map(|t| t.text.as_str())
        .collect();
    let ins: Vec<&str> = changed
        .iter()
        .filter(|t| t.kind == DiffKind::Ins)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(dels, vec!["done", "well"]);
    assert_eq!(ins, vec!["really"]);
}

#[test]
fn wer_normalizes_am_pm_plus_and_hyphenated_alphanumeric_codes() {
    assert_eq!(
        compute_wer(
            "I booked the 9:30 AM flight UA-882 from SFO to JFK on June 12th. Confirmation code: A4K-7H2. Total cost was $478.20.",
            "I booked the 9:30 a.m. flight UA882 from SFO to JFK on June 12th. Confirmation code: A4K7H2. Total cost was $478.20."
        ),
        0.0
    );
    assert_eq!(
        compute_wer(
            "Call +1 415 890 2743 at 6:00 PM.",
            "Call plus 1-415-890-2743 at 6:00 p.m."
        ),
        0.0
    );
    // Ordinary hyphenated English words still split on hyphen.
    assert_eq!(
        normalize_text_for_wer("real-time twenty-one"),
        "real time 21"
    );
}
