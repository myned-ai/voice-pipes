//! Fake providers shared by the engine's tests.
//!
//! One recogniser, one synthesiser and one language model, each configured
//! by what the test needs of it (what it says, how long it takes, whether
//! it fails) instead of a new struct per test file. A test that needs a
//! behaviour none of them has (a scripted sequence of partials, a provider
//! that records what it was sent) still writes its own; these cover the
//! plain cases that used to be copied.
//!
//! Written against the SDK's paths only, so the integration tests under
//! `voice-pipes/tests/` include this same file by path.

#![allow(
    dead_code,
    reason = "each test binary uses the subset of fakes it needs"
)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use voice_pipes_sdk::stt::{
    AudioChunk as SttAudioChunk, RecognitionRequest, SttCapability, SttError, TranscriptionResult,
};
use voice_pipes_sdk::text::{TextFragment, TextProcessor, TextProcessorError};
use voice_pipes_sdk::tts::TtsError;
use voice_pipes_sdk::{AudioFrame, CancellationToken, SttProvider, TtsProvider, async_trait};

// ── Recogniser ──────────────────────────────────────────────

/// When a [`FakeStt`] stream emits its final result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Emits {
    /// As soon as the stream opens, without reading audio; the stream then
    /// ends.
    AtOnce,
    /// Once, after the first chunk marked last, if any audio came before
    /// it; the stream then stays open until its input closes.
    AfterFirstUtterance,
    /// After every chunk marked last that had audio before it, each final
    /// marked as the end of the turn.
    AfterEachUtterance,
}

/// A recogniser that hears the same words in whatever it is given.
#[derive(Debug, Clone)]
pub(crate) struct FakeStt {
    text: String,
    sample_rate: u32,
    confidence: f32,
    emits: Emits,
    capabilities: HashSet<SttCapability>,
}

impl FakeStt {
    /// Hears `text` at once, at 16 kHz, with confidence 0.99.
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            sample_rate: 16_000,
            confidence: 0.99,
            emits: Emits::AtOnce,
            capabilities: HashSet::new(),
        }
    }

    /// The sample rate the recogniser asks for.
    #[must_use]
    pub(crate) fn with_sample_rate(mut self, sample_rate: u32) -> Self {
        self.sample_rate = sample_rate;
        self
    }

    /// The confidence on every result.
    #[must_use]
    pub(crate) fn with_confidence(mut self, confidence: f32) -> Self {
        self.confidence = confidence;
        self
    }

    /// Emit one final after the first utterance, then hold the stream open
    /// until its input closes (so a silence timer downstream can fire).
    #[must_use]
    pub(crate) fn after_first_utterance(mut self) -> Self {
        self.emits = Emits::AfterFirstUtterance;
        self
    }

    /// Emit a final, marked end-of-turn, after every utterance, and
    /// advertise streaming and end-of-turn detection.
    #[must_use]
    pub(crate) fn after_each_utterance(mut self) -> Self {
        self.emits = Emits::AfterEachUtterance;
        self.capabilities = HashSet::from([SttCapability::Streaming, SttCapability::EndOfTurn]);
        self
    }

    fn result(&self) -> TranscriptionResult {
        TranscriptionResult::new(self.text.clone(), true).with_confidence(Some(self.confidence))
    }
}

#[async_trait]
impl SttProvider for FakeStt {
    async fn transcribe(&self, _audio: &AudioFrame) -> Result<TranscriptionResult, SttError> {
        Ok(self.result())
    }

    async fn transcribe_stream(
        &self,
        _request: RecognitionRequest,
        mut audio_rx: mpsc::Receiver<SttAudioChunk>,
        tx: mpsc::Sender<TranscriptionResult>,
        _cancel: CancellationToken,
    ) -> Result<(), SttError> {
        match self.emits {
            Emits::AtOnce => {
                let _ = tx.send(self.result()).await;
            }
            Emits::AfterFirstUtterance => {
                let mut heard = false;
                while let Some(chunk) = audio_rx.recv().await {
                    heard |= !chunk.samples.is_empty();
                    if chunk.is_last {
                        break;
                    }
                }
                if heard {
                    let _ = tx.send(self.result()).await;
                }
                while audio_rx.recv().await.is_some() {}
            }
            Emits::AfterEachUtterance => {
                let mut heard = false;
                while let Some(chunk) = audio_rx.recv().await {
                    heard |= !chunk.samples.is_empty();
                    if chunk.is_last && heard {
                        let _ = tx.send(self.result().with_is_end_of_turn(Some(true))).await;
                        heard = false;
                    }
                }
            }
        }
        Ok(())
    }

    fn expected_sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn name(&self) -> &'static str {
        "mock-stt"
    }

    fn capabilities(&self) -> HashSet<SttCapability> {
        self.capabilities.clone()
    }
}

// ── Synthesiser ─────────────────────────────────────────────

/// How much audio a [`FakeTts`] returns for a request.
#[derive(Debug, Clone, Copy)]
enum Length {
    /// This many samples for each byte of the text.
    PerByte(usize),
    /// This many samples whatever the text.
    Fixed(usize),
}

/// A synthesiser that returns one frame of constant samples per request.
#[derive(Debug, Clone)]
pub(crate) struct FakeTts {
    sample_rate: u32,
    length: Length,
    fill: i16,
    delay: Duration,
    gate: Option<Arc<tokio::sync::Notify>>,
    failure: Option<String>,
    name: &'static str,
}

impl FakeTts {
    /// Silence at `sample_rate`, 100 samples for each byte of the text,
    /// returned at once.
    pub(crate) fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            length: Length::PerByte(100),
            fill: 0,
            delay: Duration::ZERO,
            gate: None,
            failure: None,
            name: "mock-tts",
        }
    }

    /// Return `samples` samples of value `fill` whatever the text.
    #[must_use]
    pub(crate) fn with_frame(mut self, samples: usize, fill: i16) -> Self {
        self.length = Length::Fixed(samples);
        self.fill = fill;
        self
    }

    /// Take this long over every request (on the tokio clock, so a paused
    /// test clock skips it).
    #[must_use]
    pub(crate) fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Hold every request until `gate` is notified, so a test can act
    /// while a turn is still producing.
    #[must_use]
    pub(crate) fn gated(mut self, gate: Arc<tokio::sync::Notify>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Fail every request with an inference error carrying `message`.
    #[must_use]
    pub(crate) fn failing(mut self, message: impl Into<String>) -> Self {
        self.failure = Some(message.into());
        self
    }

    /// The provider name reported to metrics and logs.
    #[must_use]
    pub(crate) fn named(mut self, name: &'static str) -> Self {
        self.name = name;
        self
    }
}

#[async_trait]
impl TtsProvider for FakeTts {
    async fn synthesize(&self, text: &str) -> Result<AudioFrame, TtsError> {
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        if let Some(message) = &self.failure {
            return Err(TtsError::InferenceFailed(message.clone()));
        }
        let samples = match self.length {
            Length::PerByte(each) => text.len() * each,
            Length::Fixed(samples) => samples,
        };
        Ok(AudioFrame {
            samples: vec![self.fill; samples],
            sample_rate: self.sample_rate,
            channels: 1,
        })
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn name(&self) -> &str {
        self.name
    }
}

// ── Language model ──────────────────────────────────────────

/// A language model that streams scripted replies.
///
/// A reply is a list of fragments. One reply can be set for every prompt
/// ([`FakeLlm::replying`]) and others for particular prompts
/// ([`FakeLlm::on`]); a prompt with no reply streams nothing.
#[derive(Debug, Clone, Default)]
pub(crate) struct FakeLlm {
    default_reply: Option<Vec<String>>,
    replies: HashMap<String, Vec<String>>,
    before_each: Duration,
    after_each: Duration,
    marks_end: bool,
    failure: Option<String>,
    name: &'static str,
}

impl FakeLlm {
    /// A model with no replies yet: add them with [`FakeLlm::on`].
    pub(crate) fn new() -> Self {
        Self {
            name: "mock-llm",
            ..Self::default()
        }
    }

    /// A model that answers every prompt with `fragments`, the last one
    /// marked as the end of the response.
    pub(crate) fn replying<S: Into<String>>(fragments: impl IntoIterator<Item = S>) -> Self {
        let mut llm = Self::new().marking_the_end();
        llm.default_reply = Some(fragments.into_iter().map(Into::into).collect());
        llm
    }

    /// Answer `prompt`, and only it, with `fragments`.
    #[must_use]
    pub(crate) fn on<S: Into<String>>(
        mut self,
        prompt: impl Into<String>,
        fragments: impl IntoIterator<Item = S>,
    ) -> Self {
        self.replies.insert(
            prompt.into(),
            fragments.into_iter().map(Into::into).collect(),
        );
        self
    }

    /// Wait this long before each fragment (time to first token, then
    /// time between tokens).
    #[must_use]
    pub(crate) fn with_delay_before_each(mut self, delay: Duration) -> Self {
        self.before_each = delay;
        self
    }

    /// Wait this long after each fragment.
    #[must_use]
    pub(crate) fn with_delay_after_each(mut self, delay: Duration) -> Self {
        self.after_each = delay;
        self
    }

    /// Mark the last fragment of a reply as the end of the response.
    #[must_use]
    pub(crate) fn marking_the_end(mut self) -> Self {
        self.marks_end = true;
        self
    }

    /// Fail every request with `message`.
    #[must_use]
    pub(crate) fn failing(mut self, message: impl Into<String>) -> Self {
        self.failure = Some(message.into());
        self
    }

    /// The processor name reported to metrics and logs.
    #[must_use]
    pub(crate) fn named(mut self, name: &'static str) -> Self {
        self.name = name;
        self
    }

    fn reply_to(&self, prompt: &str) -> Option<&Vec<String>> {
        self.replies.get(prompt).or(self.default_reply.as_ref())
    }

    fn failure(&self) -> Option<TextProcessorError> {
        self.failure
            .as_ref()
            .map(|message| TextProcessorError::new(self.name, message.clone()))
    }
}

#[async_trait]
impl TextProcessor for FakeLlm {
    fn name(&self) -> &str {
        self.name
    }

    async fn process(&self, input: &str) -> Result<String, TextProcessorError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        Ok(self.reply_to(input).map(|f| f.concat()).unwrap_or_default())
    }

    async fn process_stream(
        &self,
        input: &str,
        tx: mpsc::Sender<TextFragment>,
        cancel: CancellationToken,
    ) -> Result<(), TextProcessorError> {
        if let Some(error) = self.failure() {
            return Err(error);
        }
        let Some(fragments) = self.reply_to(input) else {
            return Ok(());
        };
        let last = fragments.len().saturating_sub(1);
        for (index, text) in fragments.iter().enumerate() {
            if cancel.is_cancelled() {
                return Ok(());
            }
            if !self.before_each.is_zero() {
                tokio::time::sleep(self.before_each).await;
            }
            let fragment = TextFragment::new(text.clone())
                .with_is_end_of_response(self.marks_end && index == last)
                .with_token_count(Some(1));
            let _ = tx.send(fragment).await;
            if !self.after_each.is_zero() {
                tokio::time::sleep(self.after_each).await;
            }
        }
        Ok(())
    }
}
