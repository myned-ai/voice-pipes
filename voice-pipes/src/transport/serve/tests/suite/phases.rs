//! The turn's phase, read from the tracker's flags: one test per
//! transition, and random event orders that must never leave the flags in
//! a combination without a name or leave two turns alive.

use super::common::*;
use crate::pipeline::{AudioChunk, TurnMetricsSnapshot, TurnState};
use crate::transport::serve::runner::context::ClassicSessionContext;
use crate::transport::serve::turn::TurnPhase;
use proptest::prelude::*;
use tokio_util::sync::CancellationToken;

/// The bed plus every cancellation token it has handed to a turn that
/// has not produced all its audio, so a test can ask whether an older
/// turn is still working. A turn whose audio ended has nothing left to
/// cancel: the session drops its token without cancelling it.
struct PhaseBed {
    bed: AgentTestBed,
    tokens: Vec<CancellationToken>,
    next_id: u32,
}

impl PhaseBed {
    fn new() -> Self {
        Self {
            bed: AgentTestBed::new(vec![]),
            tokens: Vec::new(),
            next_id: 1,
        }
    }

    fn phase(&self) -> Option<TurnPhase> {
        self.bed.tracker.phase()
    }

    /// A user turn commits: what `handle_utterance` does to the tracker
    /// after superseding whatever was in flight.
    async fn start_turn(&mut self) {
        let id = self.next_id;
        self.next_id += 1;
        classic_ctx!(self.bed).supersede_active_turn(id).await;
        let token = CancellationToken::new();
        self.tokens.push(token.clone());
        self.bed.tracker.start_turn(id, token);
        crate::pipeline::set_turn_state(&self.bed.turn_state, TurnState::Processing);
        while self.bed.metrics_rx.try_recv().is_ok() {}
        let snapshot = TurnMetricsSnapshot {
            utterance_id: id,
            ..TurnMetricsSnapshot::default()
        };
        let _ = self.bed.metrics_tx.try_send(snapshot);
    }

    /// One chunk of the current turn's audio reaches the session.
    async fn audio(&mut self, end_of_utterance: bool) {
        let chunk = AudioChunk::audio(vec![100i16; 320], 16_000)
            .with_end_of_utterance(end_of_utterance)
            .with_utterance_id(self.bed.tracker.current_utterance_id);
        {
            let mut ctx = classic_ctx!(self.bed);
            ctx.handle_audio_output(chunk, &None, &self.bed.state).await;
        };
        if self.bed.tracker.eou_sent {
            self.tokens.clear();
        }
    }

    /// The session loop's barge-in arm. It fires when the voice detector
    /// cancels the token the tracker holds, so with no token it never runs.
    async fn barge_in(&mut self) {
        if let Some(token) = &self.bed.tracker.current_cancel {
            token.cancel();
            self.bed.barge_in().await;
        }
    }

    async fn playback_complete(&mut self) {
        let id = self.bed.tracker.current_utterance_id;
        self.bed.playback_complete(id).await;
    }

    /// Turns still working that the tracker no longer holds: not
    /// cancelled, audio not ended, and not the current one.
    fn other_live_turns(&self) -> usize {
        let live = self.tokens.iter().filter(|t| !t.is_cancelled()).count();
        let current = self.bed.tracker.phase() == Some(TurnPhase::Producing);
        live.saturating_sub(usize::from(current))
    }

    fn drain_output(&mut self) {
        while self.bed.out_rx.try_recv().is_ok() {}
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_session_is_idle_and_a_committed_turn_is_producing() {
    let mut s = PhaseBed::new();
    assert_eq!(s.phase(), Some(TurnPhase::Idle));
    s.start_turn().await;
    assert_eq!(s.phase(), Some(TurnPhase::Producing));
    s.audio(false).await;
    assert_eq!(s.phase(), Some(TurnPhase::Producing));
}

#[tokio::test(start_paused = true)]
async fn the_end_of_the_audio_moves_the_turn_to_its_tail() {
    let mut s = PhaseBed::new();
    s.start_turn().await;
    s.audio(true).await;
    assert_eq!(s.phase(), Some(TurnPhase::Tail));
    assert_eq!(s.bed.tracker.session_aggregator.turns, 1);
}

#[tokio::test(start_paused = true)]
async fn playback_complete_finishes_a_turn_in_its_tail() {
    let mut s = PhaseBed::new();
    s.start_turn().await;
    s.audio(true).await;
    s.playback_complete().await;
    assert_eq!(s.phase(), Some(TurnPhase::Finished));
}

#[tokio::test(start_paused = true)]
async fn a_barge_in_while_producing_interrupts_the_turn() {
    let mut s = PhaseBed::new();
    s.start_turn().await;
    s.audio(false).await;
    s.barge_in().await;
    assert_eq!(s.phase(), Some(TurnPhase::Interrupted));
    assert_eq!(s.other_live_turns(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_client_cancel_while_producing_interrupts_the_turn() {
    let mut s = PhaseBed::new();
    s.start_turn().await;
    s.bed.cancel().await;
    assert_eq!(s.phase(), Some(TurnPhase::Interrupted));
    assert_eq!(s.other_live_turns(), 0);
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_in_the_tail_finishes_the_turn_without_a_second_report() {
    let mut s = PhaseBed::new();
    s.start_turn().await;
    s.audio(true).await;
    s.barge_in().await;
    assert_eq!(s.phase(), Some(TurnPhase::Finished));
    assert_eq!(s.bed.tracker.session_aggregator.turns, 1);
}

#[tokio::test(start_paused = true)]
async fn a_new_turn_from_any_ended_phase_is_producing_and_alone() {
    let mut s = PhaseBed::new();
    s.start_turn().await;
    s.start_turn().await;
    assert_eq!(s.phase(), Some(TurnPhase::Producing));
    assert_eq!(s.other_live_turns(), 0, "the superseded turn is cancelled");
    assert_eq!(s.bed.tracker.session_aggregator.turns, 1);

    s.audio(true).await;
    s.start_turn().await;
    assert_eq!(s.phase(), Some(TurnPhase::Producing));
    assert_eq!(s.other_live_turns(), 0);
    assert_eq!(
        s.bed.tracker.session_aggregator.turns, 2,
        "a turn in its tail is not reported a second time when the next one starts"
    );
}

#[derive(Debug, Clone, Copy)]
enum Op {
    StartTurn,
    Audio,
    EndOfAudio,
    BargeIn,
    ClientCancel,
    PlaybackComplete,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::StartTurn),
        Just(Op::Audio),
        Just(Op::EndOfAudio),
        Just(Op::BargeIn),
        Just(Op::ClientCancel),
        Just(Op::PlaybackComplete),
    ]
}

async fn run_ops(ops: Vec<Op>) -> Result<(), TestCaseError> {
    let mut s = PhaseBed::new();
    for (step, op) in ops.into_iter().enumerate() {
        match op {
            Op::StartTurn => s.start_turn().await,
            Op::Audio => s.audio(false).await,
            Op::EndOfAudio => s.audio(true).await,
            Op::BargeIn => s.barge_in().await,
            Op::ClientCancel => s.bed.cancel().await,
            Op::PlaybackComplete => s.playback_complete().await,
        }
        s.drain_output();
        prop_assert!(
            s.phase().is_some(),
            "step {step} ({op:?}) left flags without a phase: token {}, eou_sent {}, metrics_emitted {}",
            s.bed.tracker.current_cancel.is_some(),
            s.bed.tracker.eou_sent,
            s.bed.tracker.metrics_emitted
        );
        prop_assert_eq!(
            s.other_live_turns(),
            0,
            "step {} ({:?}) left an older turn alive",
            step,
            op
        );
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Whatever order the events come in, the flags always name a phase
    /// and at most one turn is alive.
    #[test]
    fn random_event_orders_keep_one_named_turn(ops in proptest::collection::vec(op(), 0..40)) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime");
        rt.block_on(run_ops(ops))?;
    }
}
