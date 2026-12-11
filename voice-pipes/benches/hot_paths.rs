//! Benchmarks for the code every audio frame passes through.
//!
//! Run with `cargo bench -p voice-pipes --bench hot_paths`. A change that
//! claims to make one of these paths cheaper is measured here before and
//! after; `cargo bench ... -- --save-baseline before` and
//! `-- --baseline before` do the comparison.
//!
//! The sizes are the ones the engine meets: a 20 ms frame at 16 kHz is 320
//! samples, a telephony frame at 8 kHz is 160 bytes of G.711, and a
//! synthesiser hands back audio in pieces of about a second.

#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    missing_docs,
    reason = "a benchmark: a setup that fails should stop the run"
)]

use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::extract::ws::Message;
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use voice_pipes::api::orchestrator::admission::acquire_dispatch;
use voice_pipes::api::types::{
    AcquireDispatchRequest, AdmissionConfig, OrchestratorConfig, OrchestratorState, WorkerCapacity,
    WorkerRecord, WorkerStatus,
};
use voice_pipes::audio::{AudioFrame, g711, resample};
use voice_pipes::config::OutputChunkingConfig;
use voice_pipes::pipeline::{AudioChunk, tts_task};
use voice_pipes::text::TextFragment;
use voice_pipes::transport::ServerMessage;
use voice_pipes::transport::pacer::{PacerConfig, spawn_pacer};
use voice_pipes::transport::wire::{self, BinaryHeader};
use voice_pipes::transport::ws::{decode_client_message, encode_server_message};

#[path = "../src/tests/support.rs"]
mod support;
use support::FakeTts;

/// Samples in 20 ms at 16 kHz.
const FRAME_16K: usize = 320;
/// One second at 16 kHz.
const SECOND_16K: usize = 16_000;

/// A tone, so the codecs and the resampler see something other than zeros.
fn tone(samples: usize, sample_rate: u32) -> Vec<i16> {
    (0..samples)
        .map(|i| {
            let phase = i as f32 * 440.0 * std::f32::consts::TAU / sample_rate as f32;
            (phase.sin() * 12_000.0) as i16
        })
        .collect()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime")
}

fn bench_resample(c: &mut Criterion) {
    let mut group = c.benchmark_group("resample");
    for (name, from, to) in [
        ("22050_to_16000", 22_050, 16_000),
        ("24000_to_16000", 24_000, 16_000),
        ("16000_to_8000", 16_000, 8_000),
        ("8000_to_16000", 8_000, 16_000),
    ] {
        let one_second = tone(from as usize, from);
        group.throughput(Throughput::Elements(u64::from(from)));
        group.bench_function(format!("{name}/1s"), |b| {
            b.iter_batched(
                || AudioFrame {
                    samples: one_second.clone(),
                    sample_rate: from,
                    channels: 1,
                },
                |frame| resample::resample(black_box(frame), to).unwrap(),
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_g711(c: &mut Criterion) {
    let pcm = tone(160, 8_000);
    let mulaw = g711::pcm16_to_mulaw(&pcm);
    let alaw = g711::pcm16_to_alaw(&pcm);

    let mut group = c.benchmark_group("g711");
    group.throughput(Throughput::Elements(160));
    group.bench_function("pcm16_to_mulaw/20ms", |b| {
        b.iter(|| g711::pcm16_to_mulaw(black_box(&pcm)));
    });
    group.bench_function("mulaw_to_pcm16/20ms", |b| {
        b.iter(|| g711::mulaw_to_pcm16(black_box(&mulaw)));
    });
    group.bench_function("pcm16_to_alaw/20ms", |b| {
        b.iter(|| g711::pcm16_to_alaw(black_box(&pcm)));
    });
    group.bench_function("alaw_to_pcm16/20ms", |b| {
        b.iter(|| g711::alaw_to_pcm16(black_box(&alaw)));
    });
    group.finish();
}

fn bench_wire(c: &mut Criterion) {
    let pcm = tone(FRAME_16K, 16_000);
    let bytes = wire::encode_pcm_i16(&pcm);

    let mut group = c.benchmark_group("wire");
    group.throughput(Throughput::Elements(FRAME_16K as u64));
    group.bench_function("encode_pcm_i16/20ms", |b| {
        b.iter(|| wire::encode_pcm_i16(black_box(&pcm)));
    });
    group.bench_function("decode_pcm_i16/20ms", |b| {
        b.iter(|| wire::decode_pcm_i16(black_box(&bytes)).unwrap());
    });
    group.finish();
}

fn bench_ws_codec(c: &mut Criterion) {
    let audio = ServerMessage::Audio(AudioChunk::audio(tone(FRAME_16K, 16_000), 16_000));
    let inbound = BinaryHeader::audio_pcm(7, false, false)
        .encode_with_payload(&wire::encode_pcm_i16(&tone(FRAME_16K, 16_000)));
    // The frame must be one the decoder accepts, or the number means nothing.
    assert!(
        decode_client_message(Message::Binary(inbound.clone().into()))
            .unwrap()
            .is_some()
    );

    let mut group = c.benchmark_group("ws_codec");
    group.throughput(Throughput::Elements(FRAME_16K as u64));
    group.bench_function("encode_server_audio/20ms", |b| {
        b.iter(|| encode_server_message(black_box(&audio), 7).unwrap());
    });
    group.bench_function("decode_client_audio/20ms", |b| {
        b.iter_batched(
            || Message::Binary(inbound.clone().into()),
            |frame| decode_client_message(black_box(frame)).unwrap(),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

/// One frame of a speech-to-speech session's audio, each way, as the
/// engine handles it around a provider's JSON-over-WebSocket protocol.
///
/// Up: a coalesced 20 ms microphone frame at 24 kHz becomes base64, then
/// the provider's append envelope, then the text sent. Down: a 200 ms
/// audio delta is parsed out of its envelope and decoded to samples. The
/// envelopes are the shape `OpenAI` Realtime uses; other providers differ
/// in field names only.
fn bench_realtime(c: &mut Criterion) {
    use voice_pipes::sdk::s2s::codec::{decode_pcm16_b64, encode_pcm16_b64};

    const RATE: u32 = 24_000;
    let up = tone(RATE as usize / 50, RATE);
    let down = tone(RATE as usize / 5, RATE);
    let delta = serde_json::json!({
        "type": "response.output_audio.delta",
        "response_id": "resp_0123456789abcdef",
        "item_id": "item_0123456789abcdef",
        "output_index": 0,
        "content_index": 0,
        "delta": encode_pcm16_b64(&down),
    })
    .to_string();

    let mut group = c.benchmark_group("realtime");
    group.throughput(Throughput::Elements(up.len() as u64));
    group.bench_function("uplink/base64_only/20ms", |b| {
        b.iter(|| encode_pcm16_b64(black_box(&up)));
    });
    group.bench_function("uplink/frame_to_text/20ms", |b| {
        b.iter(|| {
            let b64 = encode_pcm16_b64(black_box(&up));
            serde_json::json!({ "type": "input_audio_buffer.append", "audio": b64 }).to_string()
        });
    });
    group.throughput(Throughput::Elements(down.len() as u64));
    group.bench_function("downlink/text_to_samples/200ms", |b| {
        b.iter(|| {
            let v: serde_json::Value = serde_json::from_str(black_box(&delta)).unwrap();
            decode_pcm16_b64(v["delta"].as_str().unwrap(), RATE).unwrap()
        });
    });
    group.finish();
}

/// What the pacer costs per message when it has nothing to hold back: the
/// burst window is longer than the audio, so every frame goes straight
/// through and what is left is its bookkeeping and the extra channel hop.
fn bench_pacer(c: &mut Criterion) {
    const FRAMES: usize = 50; // one second of 20 ms frames
    let rt = runtime();
    let frame = tone(FRAME_16K, 16_000);

    let mut group = c.benchmark_group("pacer");
    group.throughput(Throughput::Elements(FRAMES as u64));
    group.bench_function("pass_through/1s_of_20ms_frames", |b| {
        b.iter(|| {
            rt.block_on(async {
                let (tx, rx) = mpsc::channel::<ServerMessage>(FRAMES + 1);
                let config = PacerConfig {
                    enabled: true,
                    pace_factor: 1.5,
                    burst_ms: 60_000,
                    max_buffer_ms: 300_000,
                };
                let mut paced = spawn_pacer(config, rx, Arc::new(AtomicBool::new(false)));
                for _ in 0..FRAMES {
                    tx.send(ServerMessage::Audio(AudioChunk::audio(
                        frame.clone(),
                        16_000,
                    )))
                    .await
                    .unwrap();
                }
                drop(tx);
                let mut seen = 0usize;
                while let Some(message) = paced.recv().await {
                    black_box(&message);
                    seen += 1;
                }
                assert_eq!(seen, FRAMES);
            });
        });
    });
    group.finish();
}

/// The synthesis stage for one reply, on a synthesiser that answers at once:
/// what is measured is the engine's own work on the audio. `resampled` takes
/// 22.05 kHz down to 16 kHz; `fixed_chunks` also cuts it into 20 ms frames,
/// which is the path a telephony session takes.
fn bench_tts_turn(c: &mut Criterion) {
    let rt = runtime();
    let chunked = OutputChunkingConfig {
        enabled: true,
        frame_ms: 20,
    };

    let mut group = c.benchmark_group("tts_turn");
    group.throughput(Throughput::Elements(SECOND_16K as u64));
    for (name, output_rate, chunking) in [
        ("native_rate", None, None),
        ("resampled", Some(16_000), None),
        ("resampled_fixed_chunks", Some(16_000), Some(chunked)),
    ] {
        group.bench_function(format!("{name}/1s"), |b| {
            b.iter(|| {
                rt.block_on(async {
                    let (frag_tx, frag_rx) = mpsc::channel::<TextFragment>(4);
                    let (audio_tx, mut audio_rx) = mpsc::channel::<AudioChunk>(256);
                    let (event_tx, _event_rx) = mpsc::channel::<ServerMessage>(16);
                    let tts = Arc::new(FakeTts::new(22_050).with_frame(22_050, 1_000));
                    let task = tokio::spawn(tts_task(
                        frag_rx,
                        audio_tx,
                        CancellationToken::new(),
                        voice_pipes::pipeline::SynthesisContext {
                            tts,
                            tts_session: Arc::new(tokio::sync::Mutex::new(None)),
                            output_rate,
                            output_chunking: chunking.clone(),
                            utterance_id: 0,
                            audit: None,
                            event_tx,
                            error_reported: Arc::new(AtomicBool::new(false)),
                            sanitize_cfg: None,
                            default_hints: None,
                        },
                    ));
                    frag_tx
                        .send(TextFragment::new("hello there").with_is_end_of_response(true))
                        .await
                        .unwrap();
                    drop(frag_tx);
                    let mut samples = 0usize;
                    while let Some(chunk) = audio_rx.recv().await {
                        samples += chunk.samples.len();
                    }
                    task.await.unwrap();
                    assert!(samples > 0, "the stage produced no audio");
                    black_box(samples)
                })
            });
        });
    }
    group.finish();
}

/// An orchestrator with `workers` workers, admission on, and `leases`
/// callers already admitted and not yet connected.
async fn orchestrator_with(workers: usize, leases: usize) -> Arc<OrchestratorState> {
    let map = dashmap::DashMap::new();
    for i in 0..workers {
        let id = format!("worker-{i:04}");
        map.insert(
            id.clone(),
            WorkerRecord {
                id,
                address: "127.0.0.1:8085".into(),
                transport_address: Some("127.0.0.1:8800".into()),
                public_transport_address: None,
                registered_at: chrono::Utc::now(),
                last_heartbeat: chrono::Utc::now(),
                status: WorkerStatus::Active,
                capacity: WorkerCapacity {
                    active_sessions: 0,
                    max_concurrent: 100_000,
                },
                pipeline_config_hash: "hash".into(),
                pipeline_name: Some("bench".into()),
                version: "0".into(),
                tags: Vec::new(),
                sessions_processed: 0,
                errors_total: 0,
                pipeline_config: None,
                available_configs: Vec::new(),
                components: Vec::new(),
                aggregate_health: None,
            },
        );
    }
    let mut config = OrchestratorConfig::default();
    config.dispatch.admission = AdmissionConfig {
        enabled: true,
        max_active_sessions: 0,
        max_per_tenant: 0,
        max_queue_size: 16,
        queue_timeout_s: 60,
        lease_ttl_s: 600,
        avg_session_duration_hint_s: 60,
    };
    let state = Arc::new(OrchestratorState {
        config,
        workers: Arc::new(map),
        sessions: Arc::new(voice_pipes::audit::InMemorySessionStore::new(32)),
        audit_store: Arc::new(voice_pipes::audit::LocalFsAuditStore::new(
            std::env::temp_dir().join("vp_bench_admission"),
        )),
        tap_store: None,
        start_time: std::time::Instant::now(),
        admission: Arc::default(),
        worker_client: voice_pipes::api::orchestrator::WorkerClient::default(),
    });
    for i in 0..leases {
        acquire(&state, i).await;
    }
    state
}

async fn acquire(state: &Arc<OrchestratorState>, caller: usize) {
    let response = acquire_dispatch(
        axum::extract::State(Arc::clone(state)),
        axum::http::HeaderMap::new(),
        axum::Json(AcquireDispatchRequest {
            tenant_id: Some(format!("tenant-{}", caller % 50)),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "caller {caller} was not admitted"
    );
}

/// One caller asking for a worker, at fleet sizes from a laptop to a large
/// deployment. Everything in it happens under the admission lock, so this
/// is also how long every other caller waits.
///
/// Every admission adds a lease, so the state would grow under the
/// measurement. Each sample therefore starts from a fresh orchestrator and
/// times only as many callers as add a tenth to its leases, scaled up to
/// the iteration count criterion asked for.
fn bench_admission(c: &mut Criterion) {
    let rt = runtime();
    let mut group = c.benchmark_group("admission");
    group.sample_size(10);
    for (workers, leases) in [
        (4, 10),
        (100, 1_000),
        (1_000, 10_000),
        // The two terms apart: many workers, then many leases.
        (1_000, 10),
        (4, 10_000),
    ] {
        group.bench_function(format!("acquire/{workers}_workers_{leases}_leases"), |b| {
            b.iter_custom(|iters| {
                if iters == 0 {
                    return std::time::Duration::ZERO;
                }
                let state = rt.block_on(orchestrator_with(workers, leases));
                let timed = iters.min((leases as u64 / 10).max(1));
                let start = std::time::Instant::now();
                for i in 0..timed {
                    rt.block_on(acquire(&state, leases + i as usize));
                }
                let per_call = start.elapsed().as_secs_f64() / timed as f64;
                std::time::Duration::from_secs_f64(per_call * iters as f64)
            });
        });
    }
    group.finish();
}

criterion_group!(
    hot_paths,
    bench_admission,
    bench_resample,
    bench_g711,
    bench_wire,
    bench_ws_codec,
    bench_realtime,
    bench_pacer,
    bench_tts_turn
);
criterion_main!(hot_paths);
