use super::super::*;
use super::common::*;
use crate::stt::SttProvider;
use crate::text::TextProcessorError;
use crate::text::{TextFragment, TextProcessor};
use crate::transport::ServerMessage;
use crate::tts::TtsProvider;
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn test_mock_pipeline_end_to_end() {
    // Wire all tasks: mic -> stt -> llm -> tts -> playback (captured)
    let (mic_tx, mic_rx) = mpsc::channel::<AudioChunk>(8);
    let (stt_tx, stt_rx) = mpsc::channel::<Utterance>(4);
    let (llm_tx, llm_rx) = mpsc::channel::<TextFragment>(8);
    let (tts_tx, mut tts_rx) = mpsc::channel::<AudioChunk>(8);

    let stt: Arc<dyn SttProvider> = Arc::new(FakeStt::new("test input"));
    let tts: Arc<dyn TtsProvider> = Arc::new(FakeTts::new(22050));

    // Use echo processor (identity)
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![]);

    let td = std::sync::Arc::new(crate::stt::turn::SilenceTimeoutDetector::new(0));
    tokio::spawn(stt_task(
        mic_rx, stt_tx, None, stt, td, None, None, 0, None, None,
    ));
    tokio::spawn(llm_task(
        stt_rx,
        llm_tx,
        processors,
        CancellationToken::new(),
    ));
    let (evt_tx, err_flag) = test_event_channel();
    tokio::spawn(tts_task(
        llm_rx,
        tts_tx,
        CancellationToken::new(),
        crate::pipeline::SynthesisContext {
            tts,
            tts_session: Arc::new(tokio::sync::Mutex::new(None)),
            output_rate: None,
            output_chunking: None,
            utterance_id: 0,
            audit: None,
            event_tx: evt_tx,
            error_reported: err_flag,
            sanitize_cfg: None,
            default_hints: None,
        },
    ));

    // Feed an utterance
    mic_tx
        .send(AudioChunk::audio(vec![0i16; 16000], 16000).with_end_of_utterance(true))
        .await
        .unwrap();

    // Drop mic_tx to eventually close the pipeline
    drop(mic_tx);

    // Should receive synthesized audio from TTS
    let chunk = tts_rx.recv().await.unwrap();
    assert_eq!(chunk.sample_rate, 22050);
    assert!(!chunk.samples.is_empty());

    // Metadata update chunk
    let meta = tts_rx.recv().await.unwrap();
    assert!(!meta.is_end_of_utterance);
    assert!(meta.samples.is_empty());

    // Sentinel marking end-of-response
    let sentinel = tts_rx.recv().await.unwrap();
    assert!(sentinel.is_end_of_utterance);
}

#[tokio::test]
async fn test_graceful_shutdown() {
    let (mic_tx, mic_rx) = mpsc::channel::<AudioChunk>(8);
    let (stt_tx, stt_rx) = mpsc::channel::<Utterance>(4);
    let (llm_tx, llm_rx) = mpsc::channel::<TextFragment>(8);
    let (tts_tx, tts_rx) = mpsc::channel::<AudioChunk>(8);

    let stt: Arc<dyn SttProvider> = Arc::new(FakeStt::new("shutdown test"));
    let tts: Arc<dyn TtsProvider> = Arc::new(FakeTts::new(22050));
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![]);

    let td = std::sync::Arc::new(crate::stt::turn::SilenceTimeoutDetector::new(0));
    let h1 = tokio::spawn(stt_task(
        mic_rx, stt_tx, None, stt, td, None, None, 0, None, None,
    ));
    let h2 = tokio::spawn(llm_task(
        stt_rx,
        llm_tx,
        processors,
        CancellationToken::new(),
    ));
    let (evt_tx, err_flag) = test_event_channel();
    let h3 = tokio::spawn(tts_task(
        llm_rx,
        tts_tx,
        CancellationToken::new(),
        crate::pipeline::SynthesisContext {
            tts,
            tts_session: Arc::new(tokio::sync::Mutex::new(None)),
            output_rate: None,
            output_chunking: None,
            utterance_id: 0,
            audit: None,
            event_tx: evt_tx,
            error_reported: err_flag,
            sanitize_cfg: None,
            default_hints: None,
        },
    ));
    // Use a simple drain consumer instead of playback_task, because
    // cpal::Stream is !Send and cannot be spawned onto tokio.
    let h4 = tokio::spawn(async move {
        let mut rx = tts_rx;
        while rx.recv().await.is_some() {}
    });

    // Drop the sender -- pipeline should drain and all tasks should complete
    drop(mic_tx);

    let results = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(h1, h2, h3, h4)
    })
    .await;

    assert!(
        results.is_ok(),
        "pipeline should shut down within 2 seconds"
    );
}

#[tokio::test]
async fn test_llm_task_cancel_stops_processing() {
    let (text_tx, text_rx) = mpsc::channel::<Utterance>(4);
    let (frag_tx, mut frag_rx) = mpsc::channel::<TextFragment>(8);

    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![]);
    let cancel = CancellationToken::new();

    tokio::spawn(llm_task(text_rx, frag_tx, processors, cancel.clone()));

    // Send an utterance.
    text_tx
        .send(Utterance {
            text: "hello world".into(),
            utterance_id: 1,
            confidence: None,
            stt_latency: None,
            stt_latency_missing: None,
            stt_audio: None,
            turn_end: None,
            endpointing_latency: None,
            source: UtteranceSource::default(),
            inference_metrics: None,
            committed_at: None,
        })
        .await
        .unwrap();

    // Receive the echo fragment (empty chain passes through).
    let frag = frag_rx.recv().await.unwrap();
    assert_eq!(frag.text, "hello world");

    // Now cancel.
    cancel.cancel();

    // Send another utterance -- should NOT be processed.
    let _ = text_tx
        .send(Utterance {
            text: "should not appear".into(),
            utterance_id: 2,
            confidence: None,
            stt_latency: None,
            stt_latency_missing: None,
            stt_audio: None,
            turn_end: None,
            endpointing_latency: None,
            source: UtteranceSource::default(),
            inference_metrics: None,
            committed_at: None,
        })
        .await;

    // Channel should close.
    let result = tokio::time::timeout(std::time::Duration::from_millis(500), frag_rx.recv()).await;

    if let Ok(Some(_)) = result {
        panic!("should not receive fragments after cancel")
    }
}

#[tokio::test]
async fn test_mic_audio_splitter() {
    let (input_tx, input_rx) = mpsc::channel::<AudioChunk>(8);
    let (stt_tx, mut stt_rx) = mpsc::channel::<AudioChunk>(8);
    let (mon_tx, mut mon_rx) = mpsc::channel::<AudioChunk>(8);

    tokio::spawn(mic_audio_splitter(input_rx, stt_tx, mon_tx));

    let chunk = AudioChunk::audio(vec![42i16; 50], 16000);
    input_tx.send(chunk.clone()).await.unwrap();

    let stt_chunk = stt_rx.recv().await.unwrap();
    let mon_chunk = mon_rx.recv().await.unwrap();
    assert_eq!(stt_chunk.samples, vec![42i16; 50]);
    assert_eq!(mon_chunk.samples, vec![42i16; 50]);

    // Drop input to close the splitter.
    drop(input_tx);
    assert!(stt_rx.recv().await.is_none());
    assert!(mon_rx.recv().await.is_none());
}

#[tokio::test]
async fn test_turn_state_transitions() {
    let state = new_turn_state();

    assert_eq!(get_turn_state(&state), TurnState::Listening);

    set_turn_state(&state, TurnState::Processing);
    assert_eq!(get_turn_state(&state), TurnState::Processing);

    set_turn_state(&state, TurnState::Speaking);
    assert_eq!(get_turn_state(&state), TurnState::Speaking);

    set_turn_state(&state, TurnState::Listening);
    assert_eq!(get_turn_state(&state), TurnState::Listening);
}

#[tokio::test]
async fn test_process_utterance_cancel() {
    let (audio_tx, mut audio_rx) = mpsc::channel::<AudioChunk>(32);
    let cancel = CancellationToken::new();
    let tts: Arc<dyn TtsProvider> = Arc::new(FakeTts::new(22050));
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![]);
    let utterance = Utterance {
        text: "hello world".into(),
        utterance_id: 1,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        endpointing_latency: None,
        source: UtteranceSource::default(),
        inference_metrics: None,
        committed_at: None,
    };

    // Cancel immediately.
    cancel.cancel();

    let handle = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(8);
            let ledger = std::sync::Arc::new(parking_lot::Mutex::new(
                crate::pipeline::types::AudioLedger::default(),
            ));
            process_utterance(
                &utterance,
                audio_tx,
                event_tx,
                cancel,
                crate::pipeline::TurnContext {
                    processors,
                    post_processors: crate::pipeline::empty_chain(),
                    tts,
                    tts_session: None,
                    output_rate: None,
                    output_chunking: None,
                    audit: None,
                    pe_tx: None,
                    ledger,
                    tts_cold_start: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    spec_manager: None,
                    sanitize_cfg: None,
                    default_tts_hints: None,
                },
            )
            .await;
        }
    });

    // Should complete quickly without producing audio.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle)
        .await
        .expect("should finish within 1s");

    // No audio should be received.
    let result = tokio::time::timeout(std::time::Duration::from_millis(100), audio_rx.recv()).await;

    assert!(
        result.is_err() || result.unwrap().is_none(),
        "no audio when cancelled before start"
    );
}

// ── min_utterance_chars filtering tests ──────────────────

struct BlockedTextProcessor;

#[async_trait]
impl TextProcessor for BlockedTextProcessor {
    fn name(&self) -> &'static str {
        "blocked-llm"
    }
    async fn process(&self, _input: &str) -> Result<String, TextProcessorError> {
        Ok(String::new())
    }
    async fn process_stream(
        &self,
        _input: &str,
        _tx: mpsc::Sender<TextFragment>,
        _cancel: CancellationToken,
    ) -> Result<(), TextProcessorError> {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn test_orchestrator_nonblocking_llm_cancel() {
    let utterance = Utterance {
        text: "hello".into(),
        utterance_id: 0,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let (audio_tx, _audio_rx) = mpsc::channel::<AudioChunk>(8);
    let (event_tx, _event_rx) = mpsc::channel::<ServerMessage>(8);
    let processors = Arc::new(vec![
        Box::new(BlockedTextProcessor) as Box<dyn TextProcessor>
    ]);
    let cancel = CancellationToken::new();

    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });

    // On the test clock: the cancel lands at 50 ms and a call that waited
    // for the processor instead would return at 5 s.
    let before = tokio::time::Instant::now();
    let ledger = Arc::new(parking_lot::Mutex::new(AudioLedger::default()));

    let _metrics = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        cancel,
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts: Arc::new(FakeTts::new(16000)),
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger,
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;

    let elapsed = before.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "process_utterance blocked on cancelled LLM task: {elapsed:?}"
    );
}

// Speculative execution coordinator tests

/// An LLM whose stream stays open after its final fragment, the way a
/// provider does while it parses usage or updates its history.
struct SlowCloseLlm;

#[async_trait]
impl TextProcessor for SlowCloseLlm {
    fn name(&self) -> &'static str {
        "slow-close-llm"
    }
    async fn process(&self, input: &str) -> Result<String, crate::text::TextProcessorError> {
        Ok(input.to_string())
    }
    async fn process_stream(
        &self,
        _input: &str,
        tx: mpsc::Sender<TextFragment>,
        _cancel: CancellationToken,
    ) -> Result<(), crate::text::TextProcessorError> {
        let _ = tx
            .send(TextFragment::new("hello there").with_is_end_of_response(true))
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        Ok(())
    }
}

/// The end-of-utterance sentinel carries the response text and follows
/// the last audio chunk promptly, even though the LLM stream has not
/// closed yet.
#[tokio::test]
async fn eou_sentinel_does_not_wait_for_the_llm_stream_to_close() {
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (event_tx, _flag) = test_event_channel();
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![Box::new(SlowCloseLlm)]);
    let utterance = Utterance {
        text: "hi".into(),
        utterance_id: 1,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let ledger = Arc::new(parking_lot::Mutex::new(AudioLedger::default()));
    let task = tokio::spawn(async move {
        process_utterance(
            &utterance,
            audio_tx,
            event_tx,
            CancellationToken::new(),
            crate::pipeline::TurnContext {
                processors,
                post_processors: Arc::new(vec![]),
                tts: Arc::new(FakeTts::new(16000)),
                tts_session: None,
                output_rate: None,
                output_chunking: None,
                audit: None,
                pe_tx: None,
                ledger,
                tts_cold_start: Arc::new(AtomicBool::new(false)),
                spec_manager: None,
                sanitize_cfg: None,
                default_tts_hints: None,
            },
        )
        .await
    });

    let mut last_audio_at: Option<std::time::Instant> = None;
    let mut eou: Option<(AudioChunk, std::time::Duration)> = None;
    while let Ok(Some(chunk)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), audio_rx.recv()).await
    {
        let now = std::time::Instant::now();
        if chunk.is_end_of_utterance {
            let gap = last_audio_at.map_or(std::time::Duration::ZERO, |t| now - t);
            eou = Some((chunk, gap));
            break;
        }
        last_audio_at = Some(now);
    }
    let (chunk, gap) = eou.expect("end-of-utterance sentinel");
    assert_eq!(chunk.full_text.as_deref(), Some("hello there"));
    assert!(
        gap < std::time::Duration::from_millis(300),
        "sentinel must not wait for the LLM stream to close: {gap:?}"
    );
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
}

/// Metric conformance for `generation_ms`: an LLM whose stream stays open
/// for 1.5 s after its last fragment took at least that long to generate,
/// and the turn says so. The task that reports it used to be aborted as soon
/// as the audio was done, so the number went missing for exactly these LLMs.
///
/// On the real clock: the engine times the LLM with `std::time::Instant`,
/// which a paused tokio clock does not move.
#[tokio::test]
async fn llm_generation_time_survives_a_stream_that_closes_after_the_audio() {
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (event_tx, _flag) = test_event_channel();
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![Box::new(SlowCloseLlm)]);
    let utterance = Utterance {
        text: "hi".into(),
        utterance_id: 1,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let drain = tokio::spawn(async move { while audio_rx.recv().await.is_some() {} });
    let snap = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts: Arc::new(FakeTts::new(16000)),
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger: Arc::new(parking_lot::Mutex::new(AudioLedger::default())),
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain.await;

    let llm = snap.component_by_kind("llm").expect("llm component span");
    let generation_ms = llm
        .extras
        .get("generation_ms")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or_else(|| panic!("generation_ms is missing: {:?}", llm.extras));
    assert!(
        (1500.0..3000.0).contains(&generation_ms),
        "the 1.5 s the stream stayed open is in generation_ms: {generation_ms}"
    );
}

#[tokio::test]
async fn agent_say_turn_has_null_llm_ttft_and_skip_reason() {
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (event_tx, _flag) = test_event_channel();
    let processors: Arc<Vec<Box<dyn TextProcessor>>> =
        Arc::new(vec![Box::new(BlockedTextProcessor)]);
    let utterance = Utterance {
        text: "Welcome aboard.".into(),
        utterance_id: 7,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::AgentSay,
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let ledger = Arc::new(parking_lot::Mutex::new(AudioLedger::default()));
    let drain = tokio::spawn(async move { while audio_rx.recv().await.is_some() {} });
    let snap = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts: Arc::new(FakeTts::new(16000)),
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger,
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain.await;

    let llm = snap.component_by_kind("llm").expect("llm component span");
    assert!(
        llm.extras.get("ttft_ms").is_none(),
        "AgentSay turn skips LLM and must not report ttft_ms=0: {:?}",
        llm.extras
    );
    assert!(
        llm.extras.get("generation_ms").is_none(),
        "AgentSay turn skips LLM and must not report generation_ms: {:?}",
        llm.extras
    );
    assert_eq!(
        llm.extras
            .get("stage_skipped_reason")
            .and_then(|v| v.as_str()),
        Some("agent_say")
    );
}

#[tokio::test]
async fn agent_say_skips_llm_timing_and_user_turn_tags_utterance_id() {
    let dir_scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_scratch
        .path()
        .join("vp_agent_say_llm_timing_audit_test");
    let _ = std::fs::remove_dir_all(&dir);
    let store: Arc<dyn crate::audit::store::AuditStore> =
        Arc::new(crate::audit::LocalFsAuditStore::new(dir.clone()));
    let session_id = "agent-say-audit";
    let audit = crate::audit::StreamingAuditSink::spawn(store, session_id.to_string(), 64);

    // 1. AgentSay greeting turn (utt 10001): must NOT emit `llm_timing`,
    //    must still audit `llm_output` and record TTS cold_start.
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (event_tx, _flag) = test_event_channel();
    let drain = tokio::spawn(async move { while audio_rx.recv().await.is_some() {} });
    let tts_cold = Arc::new(AtomicBool::new(true));
    let greeting = Utterance {
        text: "Hi! How can I help you today?".into(),
        utterance_id: 10001,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::AgentSay,
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let snap_greeting = process_utterance(
        &greeting,
        audio_tx,
        event_tx,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors: Arc::new(vec![Box::new(BlockedTextProcessor)]),
            post_processors: Arc::new(vec![]),
            tts: Arc::new(FakeTts::new(16000)),
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: Some(audit.clone()),
            pe_tx: None,
            ledger: Arc::new(parking_lot::Mutex::new(AudioLedger::default())),
            tts_cold_start: Arc::clone(&tts_cold),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain.await;

    let greeting_tts = snap_greeting
        .component_by_kind("tts")
        .expect("greeting tts span");
    assert!(
        greeting_tts.cold_start,
        "AgentSay greeting must consume TTS cold_start"
    );

    // 2. Normal user turn (utt 1): MUST emit `llm_timing` carrying `utterance_id: 1`,
    //    and TTS is now warm (`cold_start == false`).
    let (audio_tx2, mut audio_rx2) = mpsc::channel(32);
    let (event_tx2, _flag2) = test_event_channel();
    let drain2 = tokio::spawn(async move { while audio_rx2.recv().await.is_some() {} });
    let user_utt = Utterance {
        text: "Hello?".into(),
        utterance_id: 1,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::Audio,
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let snap_user = process_utterance(
        &user_utt,
        audio_tx2,
        event_tx2,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors: Arc::new(vec![]),
            post_processors: Arc::new(vec![]),
            tts: Arc::new(FakeTts::new(16000)),
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: Some(audit),
            pe_tx: None,
            ledger: Arc::new(parking_lot::Mutex::new(AudioLedger::default())),
            tts_cold_start: Arc::clone(&tts_cold),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain2.await;

    let user_tts = snap_user.component_by_kind("tts").expect("user tts span");
    assert!(
        !user_tts.cold_start,
        "user turn after greeting must be TTS warm"
    );

    let events_path = dir.join(session_id).join("events.jsonl");
    crate::audit::test_support::wait_until(crate::audit::test_support::WRITE_TIMEOUT, || {
        std::fs::read_to_string(&events_path).is_ok_and(|c| c.contains("\"llm_timing\""))
    })
    .await;

    let content = std::fs::read_to_string(&events_path).expect("events.jsonl written");
    let llm_timings: Vec<serde_json::Value> = content
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v.get("event_type").and_then(|s| s.as_str()) == Some("llm_timing"))
        .collect();

    assert_eq!(
        llm_timings.len(),
        1,
        "AgentSay must not emit llm_timing; only user turn should: {llm_timings:?}"
    );
    assert_eq!(
        llm_timings[0]
            .get("payload")
            .and_then(|p| p.get("utterance_id"))
            .and_then(serde_json::Value::as_u64),
        Some(1),
        "llm_timing payload must carry utterance_id of the user turn: {llm_timings:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn speculative_accepted_turn_has_null_llm_ttft_and_skip_reason() {
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![]);
    let tts = Arc::new(FakeTts::new(16000));
    let spec_cfg = crate::config::SpeculativeConfig {
        enabled: true,
        speculative_tts: true,
        min_partial_interval_ms: 0,
    };
    let manager = Arc::new(crate::pipeline::SpeculativeSessionManager::new(
        Arc::clone(&processors),
        Arc::<FakeTts>::clone(&tts),
        spec_cfg,
    ));
    manager.start_turn().await;
    manager.handle_partial("hello world").await;

    let start_wait = tokio::time::Instant::now();
    loop {
        let state = manager.state.lock().await;
        if !state.buffered_audio.is_empty() {
            break;
        }
        assert!(
            start_wait.elapsed() < std::time::Duration::from_secs(1),
            "timed out waiting for speculative audio"
        );
        drop(state);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (event_tx, _flag) = test_event_channel();
    let utterance = Utterance {
        text: "hello world".into(),
        utterance_id: 9,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let ledger = Arc::new(parking_lot::Mutex::new(AudioLedger::default()));
    let drain = tokio::spawn(async move { while audio_rx.recv().await.is_some() {} });
    let snap = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts,
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger,
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: Some(manager),
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain.await;

    let llm = snap.component_by_kind("llm").expect("llm component span");
    assert!(
        llm.extras.get("ttft_ms").is_none(),
        "Accepted speculative turn must not report hard-coded ttft_ms=0: {:?}",
        llm.extras
    );
    assert!(
        llm.extras.get("generation_ms").is_none(),
        "Accepted speculative turn must not report hard-coded generation_ms=0: {:?}",
        llm.extras
    );
    assert_eq!(
        llm.extras
            .get("stage_skipped_reason")
            .and_then(|v| v.as_str()),
        Some("speculative_accept")
    );

    let tts_span = snap.component_by_kind("tts").expect("tts component span");
    assert!(
        tts_span.extras.get("ttfb_ms").is_none(),
        "Accepted speculative turn must not report tts.ttfb_ms: {:?}",
        tts_span.extras
    );
    assert!(
        tts_span.extras.get("tts_wait_ms").is_none(),
        "Accepted speculative turn must not report tts.tts_wait_ms: {:?}",
        tts_span.extras
    );
    assert!(
        tts_span.extras.get("synthesis_ms").is_none(),
        "Accepted speculative turn must not report tts.synthesis_ms: {:?}",
        tts_span.extras
    );
    assert_eq!(
        tts_span
            .extras
            .get("stage_skipped_reason")
            .and_then(|v| v.as_str()),
        Some("speculative_accept")
    );
}

#[tokio::test]
async fn telescoping_stage_latencies_sum_to_commit_to_first_audio() {
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (event_tx, _flag) = test_event_channel();
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![Box::new(
        FakeLlm::replying(["Hello from delayed LLM."])
            .with_delay_before_each(std::time::Duration::from_millis(40)),
    )]);
    let tts: Arc<dyn TtsProvider> = Arc::new(
        FakeTts::new(16000)
            .with_frame(1600, 100)
            .with_delay(std::time::Duration::from_millis(30)),
    );
    let commit_start = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(10))
        .unwrap_or_else(std::time::Instant::now);
    let utterance = Utterance {
        text: "test telescoping stages".into(),
        utterance_id: 11,
        confidence: Some(0.95),
        stt_latency: Some(std::time::Duration::from_millis(25)),
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: Some(std::time::Duration::from_millis(320)),
        inference_metrics: None,
        committed_at: Some(commit_start),
    };
    let ledger = Arc::new(parking_lot::Mutex::new(AudioLedger::default()));
    let drain = tokio::spawn(async move { while audio_rx.recv().await.is_some() {} });
    let snap = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts,
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger,
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain.await;

    let llm = snap.component_by_kind("llm").expect("llm span");
    let tts_span = snap.component_by_kind("tts").expect("tts span");
    let stt_span = snap.component_by_kind("stt").expect("stt span");
    let out_span = snap.component_by_kind("output").expect("output span");

    let llm_wait = llm.extras["llm_wait_ms"].as_f64().expect("llm_wait_ms");
    let tts_wait = tts_span.extras["tts_wait_ms"]
        .as_f64()
        .expect("tts_wait_ms");
    let output_wait = tts_span.extras["output_wait_ms"]
        .as_f64()
        .expect("output_wait_ms");
    let commit_fa = tts_span.extras["commit_to_first_audio_ms"]
        .as_f64()
        .expect("commit_to_first_audio_ms");

    assert!(
        llm_wait >= 40.0,
        "llm_wait_ms should include commit queue + 40ms LLM wait: {llm_wait}"
    );
    assert!(
        tts_wait >= 25.0,
        "tts_wait_ms should include ~30ms TTS wait: {tts_wait}"
    );
    assert!(output_wait >= 0.0);
    let sum = llm_wait + tts_wait + output_wait;
    assert!(
        (sum - commit_fa).abs() <= 1.0,
        "telescoping stages ({llm_wait} + {tts_wait} + {output_wait} = {sum}) must equal commit_to_first_audio_ms ({commit_fa}) within 1ms"
    );

    assert_eq!(snap.stt_latency_ms(), Some(25));
    assert_eq!(stt_span.extras["processing_anchor"], "end_of_speech");
    assert!(stt_span.extras.get("processing_missing_reason").is_none());
    assert!(stt_span.latency_ms.is_some());
    assert!(llm.latency_ms.is_some());
    assert!(llm.finished_at_ms.is_some());
    assert!(tts_span.latency_ms.is_some());
    assert!(tts_span.finished_at_ms.is_some());
    assert!(out_span.latency_ms.is_some());
    assert!(out_span.finished_at_ms.is_some());
}

struct MultiFragmentLlm {
    fragments: Vec<String>,
}

#[async_trait]
impl TextProcessor for MultiFragmentLlm {
    fn name(&self) -> &'static str {
        "multi-fragment-llm"
    }
    async fn process(&self, input: &str) -> Result<String, TextProcessorError> {
        Ok(input.to_string())
    }
    async fn process_stream(
        &self,
        _input: &str,
        tx: mpsc::Sender<TextFragment>,
        _cancel: CancellationToken,
    ) -> Result<(), TextProcessorError> {
        let last = self.fragments.len().saturating_sub(1);
        for (i, text) in self.fragments.iter().enumerate() {
            let _ = tx
                .send(TextFragment::new(text.clone()).with_is_end_of_response(i == last))
                .await;
        }
        Ok(())
    }
}

/// Regression test: `tts_task` emits a 0-sample `final_caption` metadata update
/// at the end of every fragment. `process_utterance` must NOT push a duplicate
/// 0-ms `AudioLedgerEntry` for it, which previously doubled `text_at_offset`
/// retained text and `tts.chars` on every completed fragment.
#[tokio::test]
async fn audio_ledger_does_not_duplicate_final_caption_metadata_chunks() {
    let f1 = "For most bonsai, a well-draining, airy soil mix is best to prevent root rot.";
    let f2 = "You can mix akadama, pumice, and lava rock for good drainage.";
    let full = format!("{f1} {f2}");

    let (audio_tx, mut audio_rx) = mpsc::channel(64);
    let (event_tx, _flag) = test_event_channel();
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![Box::new(MultiFragmentLlm {
        fragments: vec![f1.to_string(), f2.to_string()],
    })]);
    // 1600 samples @ 16 kHz = 100 ms per fragment (200 ms total).
    let tts: Arc<dyn TtsProvider> = Arc::new(FakeTts::new(16000).with_frame(1600, 100));
    let utterance = Utterance {
        text: "soil?".into(),
        utterance_id: 12,
        confidence: Some(0.95),
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let ledger = Arc::new(parking_lot::Mutex::new(AudioLedger::default()));
    let drain = tokio::spawn(async move { while audio_rx.recv().await.is_some() {} });

    let snap = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts,
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger: Arc::clone(&ledger),
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain.await;

    let guard = ledger.lock();
    assert_eq!(
        guard.entries.len(),
        2,
        "ledger must contain exactly 1 entry per fragment (no 0-ms final_caption duplicates)"
    );
    assert_eq!(guard.entries[0].duration_ms, 100);
    assert_eq!(guard.entries[1].duration_ms, 100);

    // Mid-way through fragment 2 (150 ms out of 200 ms): fragment 1 must appear
    // once (not twice), separated from partial fragment 2 by a space.
    let heard = guard.text_at_offset(150).expect("heard prefix");
    assert!(
        full.starts_with(&heard),
        "retained text must be a clean prefix of the full reply; got {heard:?}"
    );
    assert_eq!(
        heard.matches(f1).count(),
        1,
        "fragment 1 must not be duplicated in retained text"
    );
    assert!(
        heard.len() < full.len(),
        "partial playback must truncate the unplayed tail; got {heard:?}"
    );

    // `tts.chars` must also reflect the true character count (not 2x).
    let tts_span = snap.component_by_kind("tts").expect("tts span");
    let expected_chars = (f1.chars().count() + f2.chars().count()) as u64;
    assert_eq!(tts_span.extras["chars"].as_u64(), Some(expected_chars));
}

#[test]
fn leading_silence_tracker_detects_onset_after_digital_silence() {
    let mut tracker = crate::pipeline::extras::LeadingSilenceTracker::default();
    // 120 ms of silence @ 16 kHz = 1920 zero samples.
    tracker.push(&vec![0i16; 1920], 16_000, 1);
    assert_eq!(tracker.leading_silence_ms(), None);

    // Follow with 40 ms of audible tone (~ -12 dBFS).
    let tone: Vec<i16> = (0..640)
        .map(|i| ((i as f64 * 0.2).sin() * 8000.0) as i16)
        .collect();
    tracker.push(&tone, 16_000, 1);
    assert_eq!(tracker.leading_silence_ms(), Some(120));

    // Subsequent chunks do not overwrite the locked onset.
    tracker.push(&vec![0i16; 1600], 16_000, 1);
    assert_eq!(tracker.leading_silence_ms(), Some(120));
}

/// Fake LLM that buffers tokens for `buffer_ms` after `first_token_ms` before
/// emitting its first speakable sentence fragment.
struct AggregatingLlm {
    first_token_ms: f64,
    buffer_ms: u64,
}

#[async_trait]
impl TextProcessor for AggregatingLlm {
    fn name(&self) -> &'static str {
        "aggregating-llm"
    }
    async fn process(&self, input: &str) -> Result<String, TextProcessorError> {
        Ok(input.to_string())
    }
    async fn process_stream(
        &self,
        _input: &str,
        tx: mpsc::Sender<TextFragment>,
        _cancel: CancellationToken,
    ) -> Result<(), TextProcessorError> {
        tokio::time::sleep(std::time::Duration::from_millis(
            self.first_token_ms as u64 + self.buffer_ms,
        ))
        .await;
        let _ = tx
            .send(
                TextFragment::new("Hello there.")
                    .with_is_end_of_response(true)
                    .with_first_token_ms(Some(self.first_token_ms))
                    .with_token_count(Some(4))
                    .with_input_tokens(Some(120))
                    .with_cached_tokens(Some(80)),
            )
            .await;
        Ok(())
    }
}

/// Fake TTS that emits `leading_silence_ms` of digital zeros before audible PCM.
struct PaddedSilenceTts {
    leading_silence_ms: usize,
}

#[async_trait]
impl TtsProvider for PaddedSilenceTts {
    fn name(&self) -> &'static str {
        "padded-silence-tts"
    }
    fn sample_rate(&self) -> u32 {
        16_000
    }
    async fn synthesize(
        &self,
        _text: &str,
    ) -> Result<voice_pipes_sdk::AudioFrame, voice_pipes_sdk::TtsError> {
        let silent_samples = self.leading_silence_ms * 16;
        let mut samples = vec![0i16; silent_samples];
        samples.extend((0..1600).map(|i| ((i as f64 * 0.2).sin() * 8000.0) as i16));
        Ok(voice_pipes_sdk::AudioFrame {
            samples,
            sample_rate: 16_000,
            channels: 1,
        })
    }
    async fn synthesize_stream(
        &self,
        _req: voice_pipes_sdk::SynthesisRequest<'_>,
        tx: mpsc::Sender<voice_pipes_sdk::AudioFrame>,
        _cancel: CancellationToken,
    ) -> Result<(), voice_pipes_sdk::TtsError> {
        let frame = self.synthesize("").await?;
        let _ = tx.send(frame).await;
        Ok(())
    }
}

#[tokio::test]
async fn orchestrate_records_leading_silence_audible_ttfb_and_text_aggregation() {
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let (event_tx, _flag) = test_event_channel();
    let processors: Arc<Vec<Box<dyn TextProcessor>>> = Arc::new(vec![Box::new(AggregatingLlm {
        first_token_ms: 20.0,
        buffer_ms: 80,
    })]);
    let tts: Arc<dyn TtsProvider> = Arc::new(PaddedSilenceTts {
        leading_silence_ms: 120,
    });
    let utterance = Utterance {
        text: "hi".into(),
        utterance_id: 42,
        confidence: Some(0.99),
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: UtteranceSource::default(),
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: None,
    };
    let ledger = Arc::new(parking_lot::Mutex::new(AudioLedger::default()));
    let drain = tokio::spawn(async move { while audio_rx.recv().await.is_some() {} });

    let snap = process_utterance(
        &utterance,
        audio_tx,
        event_tx,
        CancellationToken::new(),
        crate::pipeline::TurnContext {
            processors,
            post_processors: Arc::new(vec![]),
            tts,
            tts_session: None,
            output_rate: None,
            output_chunking: None,
            audit: None,
            pe_tx: None,
            ledger,
            tts_cold_start: Arc::new(AtomicBool::new(false)),
            spec_manager: None,
            sanitize_cfg: None,
            default_tts_hints: None,
        },
    )
    .await;
    let _ = drain.await;

    let llm_span = snap.component_by_kind("llm").expect("llm span");
    let agg_ms = llm_span.extras["text_aggregation_ms"]
        .as_u64()
        .expect("text_aggregation_ms must be recorded");
    assert!(
        agg_ms >= 50,
        "expected text_aggregation_ms >= 50ms for 80ms buffering, got {agg_ms}"
    );
    assert_eq!(llm_span.extras["input_tokens"].as_u64(), Some(120));
    assert_eq!(llm_span.extras["cached_tokens"].as_u64(), Some(80));

    let tts_span = snap.component_by_kind("tts").expect("tts span");
    let ttfb = tts_span.extras["ttfb_ms"].as_u64().expect("ttfb_ms");
    let lead = tts_span.extras["tts_leading_silence_ms"]
        .as_u64()
        .expect("tts_leading_silence_ms");
    let audible = tts_span.extras["tts_audible_ttfb_ms"]
        .as_u64()
        .expect("tts_audible_ttfb_ms");
    assert_eq!(lead, 120);
    assert_eq!(audible, ttfb + 120);
}
