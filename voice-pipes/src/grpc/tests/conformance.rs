//! Metric conformance at the gRPC seam.
//!
//! Each test puts a deliberately slow fake provider behind the in-tree gRPC
//! server, reaches it through the in-tree gRPC client, and hands that client
//! to the SDK's conformance helper. The injected delay has to survive the
//! round trip: a metric the server measures and the client drops, restamps
//! or zeroes would pass every unit test on either side and still be wrong in
//! a split deployment.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use voice_pipes_sdk::testing::{
    assert_llm_metrics_conformance, assert_stt_metrics_conformance,
    assert_tts_first_frame_conformance,
};

use crate::audio::AudioFrame;
use crate::grpc::stt_server::{SttServiceImpl, SttServiceServer};
use crate::grpc::text_server::{TextProcessorServiceImpl, TextProcessorServiceServer};
use crate::grpc::tts_server::{TtsServiceImpl, TtsServiceServer};
use crate::stt::grpc::GrpcSttProvider;
use crate::stt::{
    AudioChunk, InferenceMetrics, RecognitionRequest, SttError, SttProvider, TranscriptionResult,
};
use crate::text::grpc::GrpcTextProcessor;
use crate::text::{TextFragment, TextProcessor, TextProcessorError};
use crate::tts::grpc::GrpcTtsProvider;
use crate::tts::{SynthesisRequest, TtsError, TtsProvider};

/// The delay every fake injects before its first output.
const INJECTED: Duration = Duration::from_millis(200);

/// Bind a loopback port and return it with the endpoint a client dials.
async fn loopback() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
    (listener, endpoint)
}

// ── TTS ─────────────────────────────────────────────────────

/// Thinks for [`INJECTED`], then streams three 20 ms frames.
struct SlowFirstChunkTts;

#[async_trait::async_trait]
impl TtsProvider for SlowFirstChunkTts {
    async fn synthesize(&self, _text: &str) -> Result<AudioFrame, TtsError> {
        unreachable!("the conformance run streams")
    }

    async fn synthesize_stream(
        &self,
        _req: SynthesisRequest<'_>,
        tx: mpsc::Sender<AudioFrame>,
        _cancel: CancellationToken,
    ) -> Result<(), TtsError> {
        tokio::time::sleep(INJECTED).await;
        for _ in 0..3 {
            let frame = AudioFrame {
                samples: vec![1000; 320],
                sample_rate: 16_000,
                channels: 1,
            };
            if tx.send(frame).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    fn sample_rate(&self) -> u32 {
        16_000
    }

    fn name(&self) -> &'static str {
        "slow-first-chunk"
    }
}

/// A slow first chunk shows up as synthesis time on the client side of the
/// seam, and a slow consumer does not: the time the consumer spends holding
/// each frame is delivery wait, not compute.
#[tokio::test]
async fn grpc_tts_keeps_a_slow_first_chunk_and_leaves_out_a_slow_consumer() {
    let (listener, endpoint) = loopback().await;
    let service = TtsServiceImpl::new(
        Arc::new(SlowFirstChunkTts),
        Vec::new(),
        serde_json::Map::new(),
    );
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TtsServiceServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let client = Arc::new(GrpcTtsProvider::connect(&endpoint).await.expect("connect"));
    let component = client.as_component().expect("the client is a component");

    let consumer_delay = Duration::from_millis(60);
    let measured = assert_tts_first_frame_conformance(
        move |tx, cancel| async move {
            client
                .synthesize_stream(SynthesisRequest::new("hello there"), tx, cancel)
                .await
        },
        consumer_delay,
        INJECTED,
    )
    .await
    .expect("the first-chunk delay shows at the seam");

    let compute = measured.active_compute;
    assert_eq!(measured.delivery_wait, consumer_delay * 3);
    assert!(
        compute >= INJECTED.saturating_sub(Duration::from_millis(15)),
        "the first-chunk delay is missing from synthesis time: {compute:?}"
    );
    assert!(
        compute < INJECTED + consumer_delay * 2,
        "consumer wait leaked into synthesis time: {compute:?}"
    );

    // The client's own latency sample for the request follows the same
    // rule: the delay is in it, the 180 ms the consumer held frames is not.
    let sample_ms = component.telemetry().latency_ms.max;
    let injected_ms = INJECTED.as_millis() as u64;
    assert!(
        sample_ms + 15 >= injected_ms && sample_ms < injected_ms + 120,
        "latency sample {sample_ms} ms, expected about {injected_ms}"
    );
}

// ── Text ────────────────────────────────────────────────────

/// Sends an empty role delta at once, ingests the prompt for [`INJECTED`],
/// then streams three tokens. The first token carries the time to it, the
/// end marker the token count.
struct SlowIngestLlm;

#[async_trait::async_trait]
impl TextProcessor for SlowIngestLlm {
    fn name(&self) -> &'static str {
        "slow-ingest"
    }

    async fn process(&self, _input: &str) -> Result<String, TextProcessorError> {
        unreachable!("the conformance run streams")
    }

    async fn process_stream(
        &self,
        _input: &str,
        tx: mpsc::Sender<TextFragment>,
        _cancel: CancellationToken,
    ) -> Result<(), TextProcessorError> {
        let started = Instant::now();
        let _ = tx.send(TextFragment::new("")).await;
        tokio::time::sleep(INJECTED).await;
        let ttft = started.elapsed().as_secs_f64() * 1000.0;
        let _ = tx
            .send(TextFragment::new("Hello").with_first_token_ms(Some(ttft)))
            .await;
        let _ = tx.send(TextFragment::new(" there")).await;
        let _ = tx.send(TextFragment::new(".")).await;
        let _ = tx
            .send(
                TextFragment::new("")
                    .with_is_end_of_response(true)
                    .with_token_count(Some(3)),
            )
            .await;
        Ok(())
    }
}

/// Prompt ingest lands in `first_token_ms` across the seam, an empty delta
/// does not stamp it, and the token count arrives intact.
#[tokio::test]
async fn grpc_text_keeps_slow_prompt_ingest_in_first_token_ms() {
    let (listener, endpoint) = loopback().await;
    let service =
        TextProcessorServiceImpl::new(Arc::new(SlowIngestLlm), Vec::new(), serde_json::Map::new());
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TextProcessorServiceServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let client = Arc::new(
        GrpcTextProcessor::connect(&endpoint)
            .await
            .expect("connect"),
    );

    let ttft_ms = assert_llm_metrics_conformance(
        move |tx, cancel| async move { client.process_stream("hi", tx, cancel).await },
        INJECTED,
    )
    .await
    .expect("conformant");

    assert!(
        ttft_ms < INJECTED.as_secs_f64() * 1000.0 + 150.0,
        "first_token_ms holds more than the ingest delay: {ttft_ms}"
    );
}

// ── STT ─────────────────────────────────────────────────────

/// Decodes each utterance for [`INJECTED`] and reports that as its latency.
struct SlowDecodeStt;

#[async_trait::async_trait]
impl SttProvider for SlowDecodeStt {
    async fn transcribe(&self, _audio: &AudioFrame) -> Result<TranscriptionResult, SttError> {
        unreachable!("the conformance run streams")
    }

    async fn transcribe_stream(
        &self,
        _request: RecognitionRequest,
        mut audio_rx: mpsc::Receiver<AudioChunk>,
        tx: mpsc::Sender<TranscriptionResult>,
        cancel: CancellationToken,
    ) -> Result<(), SttError> {
        let mut samples = 0usize;
        loop {
            let chunk = tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                chunk = audio_rx.recv() => chunk,
            };
            let Some(chunk) = chunk else { return Ok(()) };
            samples += chunk.samples.len();
            if !chunk.is_last {
                continue;
            }
            let started = Instant::now();
            tokio::time::sleep(INJECTED).await;
            let wall = started.elapsed();
            let metrics = InferenceMetrics::measured(samples as f64 / 16_000.0, wall, 1)
                .with_effective_latency_ms(Some(wall.as_millis() as u64));
            let result =
                TranscriptionResult::new("hello there", true).with_inference_metrics(Some(metrics));
            if tx.send(result).await.is_err() {
                return Ok(());
            }
            samples = 0;
        }
    }

    fn expected_sample_rate(&self) -> u32 {
        16_000
    }

    fn capabilities(&self) -> std::collections::HashSet<voice_pipes_sdk::SttCapability> {
        std::collections::HashSet::new()
    }

    fn name(&self) -> &'static str {
        "slow-decode"
    }
}

/// The recogniser's own latency and real-time factor reach the pipeline
/// through the seam: present on the final, not zeroed, and holding the
/// injected decode delay.
#[tokio::test]
async fn grpc_stt_keeps_a_slow_decode_in_the_inference_metrics() {
    let (listener, endpoint) = loopback().await;
    let service = SttServiceImpl::new(Arc::new(SlowDecodeStt), Vec::new(), serde_json::Map::new());
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(SttServiceServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let client = Arc::new(GrpcSttProvider::connect(&endpoint).await.expect("connect"));

    let metrics = assert_stt_metrics_conformance(
        move |audio_rx, tx, cancel| async move {
            client
                .transcribe_stream(RecognitionRequest::default(), audio_rx, tx, cancel)
                .await
        },
        vec![0i16; 16_000],
        16_000,
        INJECTED,
    )
    .await
    .expect("conformant");

    assert_eq!(metrics.audio_duration_ms, Some(1_000));
    let rtfx = metrics.rtfx.expect("rtfx crosses the seam");
    assert!(rtfx > 1.0 && rtfx < 6.0, "{rtfx}");
}
