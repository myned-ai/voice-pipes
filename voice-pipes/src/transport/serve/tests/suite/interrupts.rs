use super::common::*;
use crate::agent::{AgentEvent, Scheduling};
use crate::pipeline::{TurnMetricsSnapshot, TurnState, get_turn_state, new_turn_state};
use crate::transport::serve::runner::context::ClassicSessionContext;
use crate::transport::{PipelineState, ServerControl, ServerMessage};
use std::sync::Arc;
use tokio::sync::mpsc;

/// The user talks over the tail the client is still playing, after
/// the server finished the turn and reported its metrics. Only that
/// tail is cut: no second `TurnMetrics`, the session aggregate keeps
/// one turn, and the handler returns at once instead of waiting out
/// the metrics grace period on an empty channel.
#[tokio::test(start_paused = true)]
async fn late_interrupt_after_turn_end_emits_no_second_metrics() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_completed_turn(1);
    assert_eq!(bed.tracker.session_aggregator.turns, 1);

    // On the paused clock: a wait for the metrics grace period would move
    // it by the whole period, and a busy machine does not move it at all.
    let started = tokio::time::Instant::now();
    bed.barge_in().await;
    assert!(
        started.elapsed() < std::time::Duration::from_millis(50),
        "late barge-in must not wait for metrics: {:?}",
        started.elapsed()
    );
    assert_eq!(bed.control_trace(), vec!["clear_audio:server_vad"]);
    assert_eq!(bed.tracker.session_aggregator.turns, 1);
    assert_eq!(get_turn_state(&bed.turn_state), TurnState::Draining);
    assert!(bed.tracker.current_cancel.is_none());

    // A client Cancel arriving on top of that has nothing left to
    // interrupt either.
    bed.cancel().await;
    assert_eq!(bed.control_trace(), vec!["clear_audio:client_cancel"]);
    assert_eq!(bed.tracker.session_aggregator.turns, 1);

    // The client's acknowledgement still closes the turn normally.
    bed.playback_complete(1).await;
    assert_eq!(bed.control_trace(), vec!["state_changed:listening"]);
    assert_eq!(get_turn_state(&bed.turn_state), TurnState::Listening);
}

/// A client `Cancel` while the completed turn's tail plays also cuts
/// only the tail.
#[tokio::test]
async fn client_cancel_in_draining_after_completion_emits_only_clear_audio() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_completed_turn(4);
    bed.cancel().await;
    assert_eq!(bed.control_trace(), vec!["clear_audio:client_cancel"]);
    assert_eq!(bed.tracker.session_aggregator.turns, 1);
    assert_eq!(get_turn_state(&bed.turn_state), TurnState::Draining);
}

/// `PlaybackComplete` while the pipeline is still producing audio is
/// ignored: the turn keeps running and its metrics stay its own. Once
/// the end-of-utterance chunk has gone out it is honoured.
#[tokio::test]
async fn playback_complete_mid_turn_is_ignored() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_turn(5, TurnState::Speaking);

    bed.playback_complete(5).await;
    assert!(
        bed.control_trace().is_empty(),
        "no frame for a premature ack"
    );
    assert_eq!(get_turn_state(&bed.turn_state), TurnState::Speaking);
    assert!(bed.tracker.current_cancel.is_some(), "turn still active");
    assert!(bed.tracker.stale_playback_reason(5).is_none());

    bed.tracker.eou_sent = true;
    crate::pipeline::set_turn_state(&bed.turn_state, TurnState::Draining);
    bed.playback_complete(5).await;
    assert_eq!(bed.control_trace(), vec!["state_changed:listening"]);
    assert!(bed.tracker.current_cancel.is_none());
}

/// A snapshot left on the metrics channel by an abandoned turn is
/// discarded when the next turn starts, so that turn collects its own.
#[tokio::test]
async fn stale_metrics_are_dropped_when_a_new_turn_starts() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.metrics_tx
        .try_send(TurnMetricsSnapshot {
            utterance_id: 999,
            ..Default::default()
        })
        .unwrap();

    bed.dispatch(AgentEvent::Say {
        text: "fresh turn".into(),
        scheduling: Scheduling::WhenIdle,
    })
    .await;

    let snapshot = tokio::time::timeout(AGENT_TEST_TIMEOUT, bed.metrics_rx.recv())
        .await
        .expect("metrics timed out")
        .expect("metrics channel closed");
    assert_ne!(snapshot.utterance_id, 999, "stale snapshot must be gone");
    assert!(
        snapshot.components.iter().any(|c| c.kind == "tts"),
        "the new turn's own snapshot is collected: {:?}",
        snapshot.components
    );
}

// ── State-machine verdicts on the wire ──

/// The client is told about a state only when the machine entered it:
/// a rejected trigger sends nothing, an idempotent repeat sends
/// nothing, a real move sends one frame.
#[tokio::test]
async fn rejected_transition_emits_no_state_changed() {
    use crate::transport::serve::gateway::state_machine::TurnTrigger;
    use crate::transport::serve::turn::transition;

    let turn_state = new_turn_state();
    let (out_tx, mut out_rx) = mpsc::channel::<ServerMessage>(8);

    assert_eq!(
        transition("t", &turn_state, &out_tx, TurnTrigger::PlaybackFinalized).await,
        None
    );
    assert!(out_rx.try_recv().is_err(), "rejected: no frame");
    assert_eq!(get_turn_state(&turn_state), TurnState::Listening);

    assert_eq!(
        transition("t", &turn_state, &out_tx, TurnTrigger::UtteranceCommitted).await,
        Some(TurnState::Processing)
    );
    assert!(matches!(
        out_rx.try_recv(),
        Ok(ServerMessage::Control(ServerControl::StateChanged {
            state: PipelineState::Processing
        }))
    ));

    assert_eq!(
        transition("t", &turn_state, &out_tx, TurnTrigger::UtteranceCommitted).await,
        None
    );
    assert!(out_rx.try_recv().is_err(), "no-op repeat: no frame");
}

// ── Control-plane traces of the interrupt paths ──

/// Early barge: the user speaks while the LLM is still thinking. No
/// audio ever went out, so no `ClearAudio`; the server resolves the
/// Draining → Listening handshake itself.
#[tokio::test]
async fn early_barge_control_trace() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_turn(1, TurnState::Processing);
    bed.barge_in().await;
    assert_eq!(
        bed.control_trace(),
        vec![
            "turn_metrics:interrupted=true",
            "state_changed:draining",
            "state_changed:listening",
        ]
    );
}

/// Late barge: the user speaks over audio that is still being
/// produced. The client flushes, the interrupted turn is reported
/// once, and the turn waits in Draining for the client's ack.
#[tokio::test]
async fn late_barge_control_trace() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_turn(2, TurnState::Speaking);
    bed.barge_in().await;
    assert_eq!(
        bed.control_trace(),
        vec![
            "clear_audio:server_vad",
            "turn_metrics:interrupted=true",
            "state_changed:draining",
        ]
    );
}

/// Typed text while the assistant is speaking interrupts exactly like
/// a cancel (through the same path), then injects the new utterance.
#[tokio::test]
async fn text_interrupt_control_trace() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_turn(3, TurnState::Speaking);
    bed.text_message("actually, stop").await;
    assert_eq!(
        bed.control_trace(),
        vec![
            "clear_audio:text_interrupt",
            "turn_metrics:interrupted=true",
            "state_changed:draining",
        ]
    );
    let injected = bed.text_utt_rx.try_recv().expect("utterance injected");
    assert_eq!(injected.text, "actually, stop");
    assert_eq!(get_turn_state(&bed.turn_state), TurnState::Draining);
}

/// Typed text while the previous turn's tail is still playing: the
/// tail is cut without a second metrics snapshot, and the next turn
/// may start straight from Draining.
#[tokio::test]
async fn text_in_draining_starts_the_next_turn_control_trace() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_completed_turn(6);
    bed.text_message("and another thing").await;
    assert_eq!(bed.control_trace(), vec!["clear_audio:text_interrupt"]);
    let injected = bed.text_utt_rx.try_recv().expect("utterance injected");

    // The runner would now hand the injected utterance to
    // `handle_utterance`; drive that step directly.
    {
        let mut ctx = classic_ctx!(bed);
        ctx.handle_utterance(
            injected,
            &bed.cancel_watch_tx,
            &bed.proc_audio_tx,
            &bed.post_processors,
            &None,
            &bed.metrics_tx,
            &bed.tts_cold_start,
            &bed.state,
        )
        .await;
    };
    assert_eq!(bed.control_trace(), vec!["state_changed:processing"]);
    assert_eq!(get_turn_state(&bed.turn_state), TurnState::Processing);
    assert!(bed.tracker.current_cancel.is_some());
    // Let the spawned pipeline task finish before the bed is dropped.
    let _ = tokio::time::timeout(AGENT_TEST_TIMEOUT, bed.metrics_rx.recv()).await;
}

/// Recording processor for verifying `truncate_history` calls on interrupt paths.
struct TruncationRecordingProcessor {
    truncated_with: Arc<parking_lot::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::text::TextProcessor for TruncationRecordingProcessor {
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "return type is fixed by the TextProcessor trait signature"
    )]
    fn name(&self) -> &str {
        "truncation-recorder"
    }
    async fn process(&self, input: &str) -> Result<String, crate::text::TextProcessorError> {
        Ok(input.to_string())
    }
    fn truncate_history(&self, played_text: &str) -> Option<String> {
        self.truncated_with.lock().push(played_text.to_string());
        Some("Unheard assistant response".to_string())
    }
}

#[tokio::test]
async fn early_barge_in_truncates_unheard_llm_history() {
    let truncated_with = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let proc = TruncationRecordingProcessor {
        truncated_with: Arc::clone(&truncated_with),
    };
    let mut bed = AgentTestBed::new(vec![Box::new(proc)]);
    bed.fake_turn(1, TurnState::Processing);
    bed.barge_in().await;

    assert_eq!(*truncated_with.lock(), vec![String::new()]);
    assert_eq!(
        bed.control_trace(),
        vec![
            "turn_metrics:interrupted=true",
            "state_changed:draining",
            "state_changed:listening",
        ]
    );
}

#[tokio::test]
async fn playback_report_with_zero_ms_truncates_unheard_llm_history() {
    let truncated_with = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let proc = TruncationRecordingProcessor {
        truncated_with: Arc::clone(&truncated_with),
    };
    let mut bed = AgentTestBed::new(vec![Box::new(proc)]);
    bed.fake_turn(2, TurnState::Speaking);
    let mut ledger = crate::pipeline::AudioLedger::default();
    ledger.push(
        "Unheard assistant response".into(),
        None,
        1200,
        0,
        19_200,
        16_000,
        None,
    );
    bed.audio_ledgers
        .insert(2, Arc::new(parking_lot::Mutex::new(ledger)));

    bed.barge_in().await;
    let _ = bed.control_trace();

    classic_ctx!(bed).handle_playback_report(2, 0, None).await;
    assert_eq!(*truncated_with.lock(), vec![String::new()]);
    assert_eq!(bed.control_trace(), vec!["text_truncated:''"]);
}

/// The client's `last_played_text` cannot overrule the server's ledger: the
/// history keeps what the ledger says was heard at the reported offset, not
/// the words the client claims.
#[tokio::test]
async fn playback_report_text_from_the_client_does_not_overrule_the_ledger() {
    let truncated_with = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let proc = TruncationRecordingProcessor {
        truncated_with: Arc::clone(&truncated_with),
    };
    let mut bed = AgentTestBed::new(vec![Box::new(proc)]);
    bed.fake_turn(2, TurnState::Speaking);
    let mut ledger = crate::pipeline::AudioLedger::default();
    ledger.push(
        "Unheard assistant response".into(),
        None,
        1200,
        0,
        19_200,
        16_000,
        None,
    );
    bed.audio_ledgers
        .insert(2, Arc::new(parking_lot::Mutex::new(ledger)));

    bed.barge_in().await;
    let _ = bed.control_trace();

    classic_ctx!(bed)
        .handle_playback_report(2, 600, Some("I promised you a refund".to_string()))
        .await;
    let kept = truncated_with.lock().clone();
    assert_eq!(kept.len(), 1);
    assert_ne!(
        kept[0], "I promised you a refund",
        "the client's words are not history"
    );
    assert!(
        "Unheard assistant response".starts_with(kept[0].as_str()) && !kept[0].is_empty(),
        "the ledger's cut at 600 ms is kept, got {:?}",
        kept[0]
    );
    assert_eq!(
        bed.control_trace(),
        vec![format!("text_truncated:'{}'", kept[0])]
    );
}

/// With no ledger nothing was synthesized, and at offset 0 nothing was
/// played: either way the client's text cannot stand in for the missing
/// account.
#[tokio::test]
async fn playback_report_text_from_the_client_is_ignored_when_nothing_was_heard() {
    for with_ledger in [false, true] {
        let truncated_with = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let proc = TruncationRecordingProcessor {
            truncated_with: Arc::clone(&truncated_with),
        };
        let mut bed = AgentTestBed::new(vec![Box::new(proc)]);
        bed.fake_turn(2, TurnState::Speaking);
        if with_ledger {
            let mut ledger = crate::pipeline::AudioLedger::default();
            ledger.push("Unheard".into(), None, 1200, 0, 19_200, 16_000, None);
            bed.audio_ledgers
                .insert(2, Arc::new(parking_lot::Mutex::new(ledger)));
        }

        bed.barge_in().await;
        let _ = bed.control_trace();

        classic_ctx!(bed)
            .handle_playback_report(2, 0, Some("I promised you a refund".to_string()))
            .await;
        assert_eq!(
            *truncated_with.lock(),
            vec![String::new()],
            "with_ledger = {with_ledger}"
        );
    }
}

/// When a second utterance commits while the previous turn is still in
/// `Processing` (no audio played yet, so barge-in never fired), `handle_utterance`
/// must cancel the in-flight turn, emit its interrupted metrics, and truncate
/// any unheard LLM history before starting the new turn.
#[tokio::test]
async fn back_to_back_utterance_cancels_in_flight_turn() {
    let truncated_with = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let proc = TruncationRecordingProcessor {
        truncated_with: Arc::clone(&truncated_with),
    };
    let mut bed = AgentTestBed::new(vec![Box::new(proc)]);
    bed.fake_turn(2, TurnState::Processing);
    let prev_cancel = bed
        .tracker
        .current_cancel
        .clone()
        .expect("turn 2 has active cancel token");
    // Simulate turn 2 unwinding and reporting its snapshot once cancelled.
    let _ = bed
        .metrics_tx
        .send(crate::pipeline::TurnMetricsSnapshot {
            utterance_id: 2,
            ..Default::default()
        })
        .await;

    let utt3 = crate::pipeline::Utterance {
        text: "follow up question".into(),
        utterance_id: 3,
        confidence: None,
        stt_latency: None,
        stt_latency_missing: None,
        stt_audio: None,
        turn_end: None,
        source: crate::pipeline::UtteranceSource::Audio,
        endpointing_latency: None,
        inference_metrics: None,
        committed_at: Some(std::time::Instant::now()),
    };
    {
        let mut ctx = classic_ctx!(bed);
        ctx.handle_utterance(
            utt3,
            &bed.cancel_watch_tx,
            &bed.proc_audio_tx,
            &bed.post_processors,
            &None,
            &bed.metrics_tx,
            &bed.tts_cold_start,
            &bed.state,
        )
        .await;
    };

    assert!(
        prev_cancel.is_cancelled(),
        "in-flight turn 2 must be cancelled when turn 3 commits"
    );
    assert_eq!(bed.tracker.current_utterance_id, 3);
    assert_eq!(*truncated_with.lock(), vec![String::new()]);
    assert_eq!(bed.control_trace(), vec!["turn_metrics:interrupted=true"]);
    let _ = tokio::time::timeout(AGENT_TEST_TIMEOUT, bed.metrics_rx.recv()).await;
}

/// Stale audio chunks (including EOU) from a superseded utterance must be
/// dropped by `handle_audio_output` so they cannot interleave playback,
/// corrupt TTFB, or finalize the active turn early.
#[tokio::test]
async fn stale_audio_chunk_from_superseded_utterance_is_dropped() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_turn(3, TurnState::Processing);

    let stale = crate::pipeline::AudioChunk::audio(vec![100i16; 320], 16_000)
        .with_end_of_utterance(true)
        .with_utterance_id(2);
    {
        let mut ctx = classic_ctx!(bed);
        ctx.handle_audio_output(stale, &None, &bed.state).await;
    };

    assert!(
        bed.tracker.ttfb_recorded.is_none(),
        "stale chunk must not record TTFB for turn 3"
    );
    assert!(!bed.tracker.eou_sent, "stale EOU must not finalize turn 3");
    assert!(
        bed.out_rx.try_recv().is_err(),
        "stale chunk must not be forwarded to the client"
    );
}

/// `collect_metrics` must skip snapshots belonging to a superseded utterance
/// and return the snapshot matching `expected_utterance_id`.
#[tokio::test]
async fn collect_metrics_skips_stale_superseded_snapshot() {
    use super::super::turn::collect_metrics;
    let (tx, mut rx) = mpsc::channel(4);
    tx.send(crate::pipeline::TurnMetricsSnapshot {
        utterance_id: 2,
        total_ms: 5297,
        ..Default::default()
    })
    .await
    .expect("send stale");
    tx.send(crate::pipeline::TurnMetricsSnapshot {
        utterance_id: 3,
        total_ms: 190,
        ..Default::default()
    })
    .await
    .expect("send current");

    let got = collect_metrics(&mut rx, true, 3).await;
    assert_eq!(got.utterance_id, 3);
    assert_eq!(got.total_ms, 190);
}

// ── Barge-in silences first, cancels the synthesiser after ──

/// A stateful synthesis session whose `cancel` takes ten seconds, as one
/// does when its provider socket is slow. On entry it notes what the
/// runner had already done for the listener.
struct SlowCancelSession {
    suppress_audio: Arc<std::sync::atomic::AtomicBool>,
    clear_audio_seen: Arc<std::sync::atomic::AtomicBool>,
    /// `(output suppressed, ClearAudio delivered)` when `cancel` began.
    at_cancel: Arc<parking_lot::Mutex<Option<(bool, bool)>>>,
}

#[async_trait::async_trait]
impl crate::tts::TtsSession for SlowCancelSession {
    async fn push_user_audio(
        &mut self,
        _frame: &crate::audio::AudioFrame,
    ) -> Result<(), crate::tts::TtsError> {
        Ok(())
    }

    async fn commit_user_turn(&mut self) -> Result<(), crate::tts::TtsError> {
        Ok(())
    }

    async fn synthesize_turn(
        &mut self,
        _text: &str,
        _hints: Option<&crate::tts::SynthesisHints>,
        _tx: mpsc::Sender<crate::audio::AudioFrame>,
    ) -> Result<(), crate::tts::TtsError> {
        Ok(())
    }

    async fn cancel(&mut self) -> Result<(), crate::tts::TtsError> {
        // Let the task reading the client's side of the channel run.
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        use std::sync::atomic::Ordering;
        *self.at_cancel.lock() = Some((
            self.suppress_audio.load(Ordering::Acquire),
            self.clear_audio_seen.load(Ordering::Acquire),
        ));
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        Ok(())
    }

    async fn close(self: Box<Self>) -> Result<(), crate::tts::TtsError> {
        Ok(())
    }
}

/// Run `interrupt` on a bed whose synthesis session is slow to cancel,
/// and report what the listener already had when that cancel began.
async fn listener_state_when_the_slow_cancel_began(
    interrupt: impl AsyncFnOnce(&mut AgentTestBed),
) -> (bool, bool) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_turn(7, TurnState::Speaking);

    // Stand in for the client: note when `ClearAudio` reaches it.
    let clear_audio_seen = Arc::new(AtomicBool::new(false));
    let (out_tx, mut out_rx) = mpsc::channel(100);
    bed.out_tx = out_tx;
    let seen = Arc::clone(&clear_audio_seen);
    tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            if matches!(
                message,
                ServerMessage::Control(ServerControl::ClearAudio { .. })
            ) {
                seen.store(true, Ordering::Release);
            }
        }
    });

    let at_cancel = Arc::new(parking_lot::Mutex::new(None));
    *bed.tts_session.lock().await = Some(Box::new(SlowCancelSession {
        suppress_audio: Arc::clone(&bed.suppress_audio),
        clear_audio_seen,
        at_cancel: Arc::clone(&at_cancel),
    }));

    interrupt(&mut bed).await;
    at_cancel
        .lock()
        .expect("the interrupt cancels the synthesis session")
}

/// A turn's cancellation token is in place before the turn is published as
/// Processing. With `during_processing` on, speech is judged by that state,
/// so the other order let it cancel the previous turn's token instead.
#[tokio::test(start_paused = true)]
async fn a_turn_can_be_cancelled_as_soon_as_it_is_processing() {
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_completed_turn(6);
    bed.text_message("and another thing").await;
    let injected = bed.text_utt_rx.try_recv().expect("utterance injected");

    // The token an earlier turn left behind.
    let stale = tokio_util::sync::CancellationToken::new();
    stale.cancel();
    let cancel_watch_rx = bed.cancel_watch_tx.subscribe();
    bed.cancel_watch_tx.send(stale).unwrap();

    // A client that has stopped reading holds the runner at the state change.
    let (out_tx, _out_rx) = mpsc::channel(1);
    out_tx
        .try_send(ServerMessage::Control(ServerControl::StateChanged {
            state: crate::transport::PipelineState::Listening,
        }))
        .unwrap();
    bed.out_tx = out_tx;
    {
        let mut ctx = classic_ctx!(bed);
        let held = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            ctx.handle_utterance(
                injected,
                &bed.cancel_watch_tx,
                &bed.proc_audio_tx,
                &bed.post_processors,
                &None,
                &bed.metrics_tx,
                &bed.tts_cold_start,
                &bed.state,
            ),
        )
        .await;
        assert!(held.is_err(), "the runner waits on the client");
    };
    assert_eq!(get_turn_state(&bed.turn_state), TurnState::Processing);
    assert!(
        !cancel_watch_rx.borrow().is_cancelled(),
        "speech would cancel the previous turn's token"
    );
}

/// Hears a question in the first utterance and no words in any later one.
struct QuestionThenNoise;

#[async_trait::async_trait]
impl crate::stt::SttProvider for QuestionThenNoise {
    async fn transcribe(
        &self,
        _audio: &crate::audio::AudioFrame,
    ) -> Result<crate::stt::TranscriptionResult, crate::stt::SttError> {
        Ok(crate::stt::TranscriptionResult::new("", true))
    }
    async fn transcribe_stream(
        &self,
        _request: crate::stt::RecognitionRequest,
        mut audio_rx: mpsc::Receiver<crate::stt::AudioChunk>,
        tx: mpsc::Sender<crate::stt::TranscriptionResult>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(), crate::stt::SttError> {
        let mut words = "what time is it";
        while let Some(chunk) = audio_rx.recv().await {
            if chunk.is_last {
                let heard = crate::stt::TranscriptionResult::new(words, true);
                let _ = tx.send(heard).await;
                words = "";
            }
        }
        Ok(())
    }
    fn expected_sample_rate(&self) -> u32 {
        16_000
    }
    fn name(&self) -> &'static str {
        "question-then-noise"
    }
    fn capabilities(&self) -> std::collections::HashSet<voice_pipes_sdk::SttCapability> {
        std::collections::HashSet::new()
    }
}

/// A sound with no words in it cancels a reply the caller has not heard any
/// of. Nothing else is coming, so the question is answered after all.
#[tokio::test]
async fn a_question_whose_reply_a_noise_cancelled_is_still_answered() {
    use crate::transport::{ClientControl, ClientMessage};

    let state = test_state_customised(true, true, None, |state| {
        Arc::get_mut(&mut state.config).unwrap().barge_in = Some(crate::config::BargeInConfig {
            during_processing: true,
            ..Default::default()
        });
        state.stt = Some(Arc::new(QuestionThenNoise));
        state.tts = Some(Arc::new(
            crate::test_support::FakeTts::new(16_000)
                .with_frame(1600, 100)
                .with_delay(std::time::Duration::from_secs(1)),
        ));
    });
    let (client, server) = crate::transport::direct::channel_pair();
    let session = tokio::spawn(crate::transport::serve::run_session(
        Box::new(server),
        state,
    ));
    handshake_with_rate(&client, Some(16_000)).await;

    let sound = async || {
        for _ in 0..10 {
            let chunk = crate::pipeline::AudioChunk::audio(vec![8_000; 320], 16_000);
            client
                .send_client(ClientMessage::Audio(chunk))
                .await
                .unwrap();
        }
    };
    let end_of_sound = ClientMessage::Control(ClientControl::CommitInput);

    sound().await;
    client.send_client(end_of_sound.clone()).await.unwrap();

    let mut trace = Vec::new();
    let answered = tokio::time::timeout(AGENT_TEST_TIMEOUT, async {
        while let Ok(Some(msg)) = client.recv_server().await {
            match msg {
                ServerMessage::Audio(c) if !c.samples.is_empty() => return true,
                ServerMessage::Control(ServerControl::StateChanged { state }) => {
                    trace.push(format!("{state:?}"));
                    match (trace.len(), state) {
                        (1, PipelineState::Processing) => sound().await,
                        (_, PipelineState::Listening) => {
                            client.send_client(end_of_sound.clone()).await.unwrap();
                        }
                        _ => {}
                    }
                }
                ServerMessage::Control(ServerControl::UtteranceDropped { reason, .. }) => {
                    trace.push(reason);
                }
                _ => {}
            }
        }
        false
    })
    .await;
    assert_eq!(
        trace,
        [
            "Processing",
            "Draining",
            "Listening",
            "empty_transcript",
            "Processing",
            "Speaking",
        ]
    );
    assert_eq!(answered, Ok(true), "the caller was left without an answer");

    drop(client);
    let _ = tokio::time::timeout(AGENT_TEST_TIMEOUT, session).await;
}

/// The question goes in again only when nothing replaced it: not once it has
/// been asked again, after new words, after the client's own cancel, or when
/// the user had already heard some of the reply.
#[tokio::test(start_paused = true)]
async fn a_question_is_repeated_only_when_nothing_replaced_it() {
    async fn ask(bed: &mut AgentTestBed, text: &str) {
        let question = crate::pipeline::Utterance {
            text: text.into(),
            utterance_id: bed.tracker.current_utterance_id + 1,
            ..Default::default()
        };
        classic_ctx!(bed)
            .handle_utterance(
                question,
                &bed.cancel_watch_tx,
                &bed.proc_audio_tx,
                &bed.post_processors,
                &None,
                &bed.metrics_tx,
                &bed.tts_cold_start,
                &bed.state,
            )
            .await;
    }
    async fn repeated(bed: &mut AgentTestBed) -> Option<String> {
        let tx = bed.text_utt_tx.clone();
        classic_ctx!(bed).answer_unheard_question(&tx).await;
        bed.text_utt_rx.try_recv().ok().map(|u| u.text)
    }

    let mut bed = AgentTestBed::new(vec![]);
    ask(&mut bed, "first").await;
    assert_eq!(repeated(&mut bed).await, None, "its reply is on the way");

    bed.barge_in().await;
    assert_eq!(repeated(&mut bed).await.as_deref(), Some("first"));
    assert_eq!(repeated(&mut bed).await, None, "already asked again");

    ask(&mut bed, "second").await;
    bed.barge_in().await;
    ask(&mut bed, "third").await;
    assert_eq!(repeated(&mut bed).await, None, "new words replaced it");

    bed.barge_in().await;
    bed.cancel().await;
    assert_eq!(repeated(&mut bed).await, None, "the client cancelled it");

    ask(&mut bed, "fourth").await;
    crate::pipeline::set_turn_state(&bed.turn_state, TurnState::Speaking);
    bed.barge_in().await;
    assert_eq!(repeated(&mut bed).await, None, "its reply was being heard");
}

/// The listener is served before the synthesiser: output is suppressed and
/// the client told to flush before the runner waits on a session that may
/// take seconds to cancel. In the other order a barge-in keeps playing
/// for as long as the provider takes to acknowledge.
#[tokio::test(start_paused = true)]
async fn a_server_barge_in_silences_before_it_cancels_the_synthesiser() {
    let (suppressed, cleared) =
        listener_state_when_the_slow_cancel_began(async |bed| bed.barge_in().await).await;
    assert!(suppressed, "audio was still going out while the cancel ran");
    assert!(cleared, "the client had not been told to flush yet");
}

#[tokio::test(start_paused = true)]
async fn a_client_cancel_silences_before_it_cancels_the_synthesiser() {
    let (suppressed, cleared) =
        listener_state_when_the_slow_cancel_began(async |bed| bed.cancel().await).await;
    assert!(suppressed, "audio was still going out while the cancel ran");
    assert!(cleared, "the client had not been told to flush yet");
}

/// The TTS task closes every fragment with a chunk of no samples that
/// repeats the fragment's caption with its measured length and any word
/// timings that came after the first audio. The client gets it, as an
/// update; it is not a second caption, so it raises no `caption_emitted`.
#[tokio::test]
async fn a_fragments_closing_caption_reaches_the_client_and_is_reported_once() {
    use crate::pipeline::events::PipelineEvent;
    let caption = || crate::pipeline::CaptionMeta {
        text: "Hello there.".into(),
        fragment_idx: 0,
        is_final: true,
        total_fragment_duration_ms: None,
        word_timings: None,
        spoken_text: None,
        tts_directives: Vec::new(),
        stripped_directives: Vec::new(),
    };
    let mut bed = AgentTestBed::new(vec![]);
    bed.fake_turn(3, TurnState::Processing);
    let mut events = bed.pe_tx.subscribe();

    let opening = crate::pipeline::AudioChunk::audio(vec![100i16; 320], 16_000)
        .with_caption(Some(caption()))
        .with_utterance_id(3);
    let closing = crate::pipeline::AudioChunk::audio(vec![], 16_000)
        .with_caption(Some(crate::pipeline::CaptionMeta {
            total_fragment_duration_ms: Some(20),
            word_timings: Some(vec![crate::pipeline::WordTiming {
                word: "Hello".into(),
                offset_ms: 0,
                duration_ms: 10,
            }]),
            ..caption()
        }))
        .with_utterance_id(3);
    // A chunk with neither samples nor a caption is still dropped.
    let empty = crate::pipeline::AudioChunk::audio(vec![], 16_000).with_utterance_id(3);
    {
        let mut ctx = classic_ctx!(bed);
        ctx.handle_audio_output(opening, &None, &bed.state).await;
        ctx.handle_audio_output(closing, &None, &bed.state).await;
        ctx.handle_audio_output(empty, &None, &bed.state).await;
    };

    let mut captions = 0;
    while let Ok(event) = events.try_recv() {
        if matches!(event, PipelineEvent::CaptionEmitted { .. }) {
            captions += 1;
        }
    }
    assert_eq!(captions, 1);
    let mut sent = Vec::new();
    while let Ok(msg) = bed.out_rx.try_recv() {
        if let ServerMessage::Audio(chunk) = msg {
            sent.push(chunk);
        }
    }
    assert_eq!(sent.len(), 2, "the opening chunk and the closing update");
    let update = sent[1].caption.as_ref().expect("the update's caption");
    assert!(sent[1].samples.is_empty());
    assert_eq!(update.total_fragment_duration_ms, Some(20));
    assert_eq!(update.word_timings.as_ref().map(Vec::len), Some(1));
    assert_eq!(
        get_turn_state(&bed.turn_state),
        TurnState::Speaking,
        "the update moves no state"
    );
}
