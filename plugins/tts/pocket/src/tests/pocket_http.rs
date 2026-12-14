use voice_pipes_sdk::{TtsConfig, TtsError, TtsFactory, TtsProvider};

use crate::config::{
    DEFAULT_SILENT_START_PEAK, DEFAULT_SILENT_START_RETRIES, PocketHttpConfig, SAMPLE_RATE,
    SilentStartGuard, is_remote_voice,
};
use crate::factory::PocketHttpTtsFactory;
use crate::provider::SilentStartProbe;

/// A URL-shaped voice hint must not reach the sidecar unless
/// the operator opted in — the sidecar would fetch it (SSRF surface).
#[test]
fn remote_voice_urls_are_refused_by_default() {
    let cfg = TtsConfig::new("pocket-http");
    let parsed = PocketHttpConfig::from_tts_config(&cfg).unwrap();
    assert!(!parsed.allow_voice_urls);
    for v in [
        "http://169.254.169.254/latest",
        "https://x.example/voice.wav",
        "hf://org/repo",
    ] {
        assert!(is_remote_voice(v), "{v}");
    }
    assert!(!is_remote_voice("alba"));
    assert!(!is_remote_voice("voices/alba.wav"));

    let mut opts = std::collections::HashMap::new();
    opts.insert("allow_voice_urls".to_string(), serde_json::json!(true));
    let cfg_on = cfg.with_options(opts);
    assert!(
        PocketHttpConfig::from_tts_config(&cfg_on)
            .unwrap()
            .allow_voice_urls
    );
}

fn make_wav_header(data_len: u32) -> Vec<u8> {
    // Canonical 44-byte PCM WAV header: 24 kHz mono i16.
    let sr: u32 = SAMPLE_RATE;
    let byte_rate: u32 = sr * 2;
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36u32 + data_len).to_le_bytes());
    h.extend_from_slice(b"WAVE");
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&1u16.to_le_bytes()); // mono
    h.extend_from_slice(&sr.to_le_bytes());
    h.extend_from_slice(&byte_rate.to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes()); // block align
    h.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_len.to_le_bytes());
    h
}

#[test]
fn factory_validates_endpoint_scheme() {
    let f = PocketHttpTtsFactory;
    let cfg = TtsConfig::new("pocket-http").with_endpoint(Some("ftp://nope".into()));
    let errs = f.validate(&cfg);
    assert!(errs.iter().any(|e| e.field == "endpoint"));
}

#[test]
fn factory_accepts_minimal_config() {
    let f = PocketHttpTtsFactory;
    let cfg = TtsConfig::new("pocket-http");
    assert!(f.validate(&cfg).is_empty());
}

// ── Silent-start guard ───────────────────────────────────

#[test]
fn silent_start_guard_defaults_and_disable() {
    let mut cfg = TtsConfig::new("pocket-http");
    let g = PocketHttpConfig::from_tts_config(&cfg)
        .unwrap()
        .silent_start
        .expect("guard on by default");
    assert_eq!(g.window_samples, 48_000); // 2 s @ 24 kHz
    assert_eq!(g.peak_threshold, DEFAULT_SILENT_START_PEAK);
    assert_eq!(g.retries, DEFAULT_SILENT_START_RETRIES);

    cfg.options
        .insert("silent_start_ms".into(), serde_json::json!(0));
    assert!(
        PocketHttpConfig::from_tts_config(&cfg)
            .unwrap()
            .silent_start
            .is_none()
    );
}

#[test]
fn probe_trips_only_after_a_silent_window() {
    let guard = SilentStartGuard {
        window_samples: 100,
        peak_threshold: 500,
        retries: 1,
    };
    let mut p = SilentStartProbe::new(guard);
    p.observe(&[10i16; 60]);
    assert_eq!(p.silent(), None, "window not complete yet");
    p.observe(&[-20i16; 60]);
    assert_eq!(p.silent(), Some(20), "whole window quiet");

    let mut p = SilentStartProbe::new(guard);
    p.observe(&[10i16; 50]);
    p.observe(&[0, 0, 800, 0]); // sound inside the window
    p.observe(&[0i16; 200]);
    assert_eq!(
        p.silent(),
        None,
        "a peak above threshold clears it for good"
    );
}

/// In-process `pocket-tts serve` stand-in: answers `POST /tts` with a
/// scripted sequence of WAV bodies and counts the requests.
type MockState = (
    std::sync::Arc<Vec<Vec<u8>>>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
);

async fn mock_sidecar(
    bodies: Vec<Vec<u8>>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use axum::{Router, routing::post};
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let state = (std::sync::Arc::new(bodies), std::sync::Arc::clone(&hits));
    let app =
        Router::new()
            .route(
                "/tts",
                post(
                    move |axum::extract::State((bodies, hits)): axum::extract::State<
                        MockState,
                    >| async move {
                        let n = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = bodies[n.min(bodies.len() - 1)].clone();
                        ([("content-type", "audio/wav")], body)
                    },
                ),
            )
            .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), hits)
}

/// A sidecar that holds its reply for `delay` before answering.
async fn slow_sidecar(body: Vec<u8>, delay: std::time::Duration) -> String {
    use axum::{Router, routing::post};
    let app = Router::new().route(
        "/tts",
        post(move || {
            let body = body.clone();
            async move {
                tokio::time::sleep(delay).await;
                ([("content-type", "audio/wav")], body)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn wav(samples: &[i16]) -> Vec<u8> {
    let mut out = make_wav_header((samples.len() * 2) as u32);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn silence(secs: f32) -> Vec<i16> {
    vec![7i16; (SAMPLE_RATE as f32 * secs) as usize]
}

fn speech(secs: f32) -> Vec<i16> {
    (0..(SAMPLE_RATE as f32 * secs) as usize)
        .map(|i| if i % 2 == 0 { 8000 } else { -8000 })
        .collect()
}

fn provider_for(endpoint: &str, options: &[(&str, serde_json::Value)]) -> Box<dyn TtsProvider> {
    let cfg = TtsConfig::new("pocket-http")
        .with_endpoint(Some(endpoint.into()))
        .with_voice(Some("hr".into()))
        .with_options(
            options
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        );
    PocketHttpTtsFactory
        .build(&cfg, &voice_pipes_sdk::BuildContext::new())
        .unwrap()
}

/// The failure seen in production: the first response is 3 s of
/// near-silence (the model ran to its cap). The guard must abandon it
/// after the 1 s window and fetch the fragment again.
#[tokio::test]
async fn silent_first_attempt_is_retried() {
    let mut good = silence(0.3);
    good.extend(speech(1.0));
    let (endpoint, hits) = mock_sidecar(vec![wav(&silence(3.0)), wav(&good)]).await;
    let tts = provider_for(&endpoint, &[("silent_start_ms", serde_json::json!(1000))]);

    let frame = tts.synthesize("Moj najdraži izum.").await.unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    let peak = frame
        .samples
        .iter()
        .map(|s| s.saturating_abs())
        .max()
        .unwrap();
    assert_eq!(peak, 8000, "the retry's speech must reach the caller");
    // The abandoned attempt contributed at most its probe window.
    let total_s = frame.samples.len() as f32 / SAMPLE_RATE as f32;
    assert!(total_s < 2.6, "{total_s} s: silent attempt not cut short");
}

#[tokio::test]
async fn speaking_first_attempt_is_not_retried() {
    let mut good = silence(0.5);
    good.extend(speech(0.8));
    let (endpoint, hits) = mock_sidecar(vec![wav(&good), wav(&silence(3.0))]).await;
    let tts = provider_for(&endpoint, &[("silent_start_ms", serde_json::json!(1000))]);
    let expected_len = good.len();
    let frame = tts.synthesize("Dobar dan.").await.unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(frame.samples.len(), expected_len);
}

/// Every attempt silent: the last one streams to completion so the
/// pipeline still gets a fragment (today's behaviour), and the request
/// count is bounded by `silent_start_retries`.
#[tokio::test]
async fn all_silent_attempts_fall_back_to_the_last_full_stream() {
    let (endpoint, hits) = mock_sidecar(vec![wav(&silence(3.0))]).await;
    let tts = provider_for(
        &endpoint,
        &[
            ("silent_start_ms", serde_json::json!(1000)),
            ("silent_start_retries", serde_json::json!(2)),
        ],
    );
    let frame = tts.synthesize("…").await.unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    // Two probe windows (1 s each, cut at the next ~100 ms frame) + one
    // full 3 s stream.
    let total_s = frame.samples.len() as f32 / SAMPLE_RATE as f32;
    assert!((4.9..=5.6).contains(&total_s), "{total_s}");
}

#[tokio::test]
async fn guard_disabled_streams_silence_once() {
    let (endpoint, hits) = mock_sidecar(vec![wav(&silence(2.0))]).await;
    let tts = provider_for(&endpoint, &[("silent_start_ms", serde_json::json!(0))]);
    let frame = tts.synthesize("…").await.unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(frame.samples.len(), (SAMPLE_RATE * 2) as usize);
}

// ── Malformed responses ─────────────────────────────────

/// The sidecar always sends WAV, so a body without a header is refused
/// rather than played as noise.
#[tokio::test]
async fn a_body_without_a_wav_header_is_refused() {
    let raw: Vec<u8> = speech(0.2).iter().flat_map(|s| s.to_le_bytes()).collect();
    let (endpoint, _) = mock_sidecar(vec![raw]).await;
    let err = provider_for(&endpoint, &[])
        .synthesize("Dobar dan.")
        .await
        .unwrap_err();
    assert!(
        matches!(err, TtsError::InferenceFailed(ref m) if m.contains("not WAV")),
        "{err:?}"
    );
}

/// A response cut off inside its header, or an empty one, is an error, not
/// a success with no audio.
#[tokio::test]
async fn a_body_ending_inside_its_header_is_an_error() {
    for body in [make_wav_header(0)[..30].to_vec(), Vec::new()] {
        let (endpoint, _) = mock_sidecar(vec![body.clone()]).await;
        let err = provider_for(&endpoint, &[])
            .synthesize("Dobar dan.")
            .await
            .unwrap_err();
        assert!(
            matches!(err, TtsError::InferenceFailed(_)),
            "{} bytes: {err:?}",
            body.len()
        );
    }
}

/// A header whose `data` chunk never starts within the header limit is an
/// error rather than a buffer that grows with the body.
#[tokio::test]
async fn a_header_without_a_data_chunk_is_an_error() {
    let mut body = b"RIFF\0\0\0\0WAVE".to_vec();
    for _ in 0..1200 {
        body.extend_from_slice(b"junk\0\0\0\0");
    }
    let (endpoint, _) = mock_sidecar(vec![body]).await;
    let err = provider_for(&endpoint, &[])
        .synthesize("Dobar dan.")
        .await
        .unwrap_err();
    assert!(
        matches!(err, TtsError::InferenceFailed(ref m) if m.contains("data chunk")),
        "{err:?}"
    );
}

/// A complete header with no samples after it is no audio: an error, not
/// a reply the caller never hears.
#[tokio::test]
async fn a_header_with_no_samples_is_an_error() {
    let (endpoint, _) = mock_sidecar(vec![wav(&[])]).await;
    let err = provider_for(&endpoint, &[("silent_start_retries", serde_json::json!(0))])
        .synthesize("Dobar dan.")
        .await
        .unwrap_err();
    assert!(matches!(err, TtsError::InferenceFailed(_)), "{err:?}");
}

/// A chunk after the declared `data` size is metadata, not audio.
#[tokio::test]
async fn a_chunk_after_the_audio_is_not_played() {
    let samples = speech(0.2);
    let mut body = wav(&samples);
    body.extend_from_slice(b"LIST\x08\0\0\0metadata");
    let (endpoint, _) = mock_sidecar(vec![body]).await;
    let frame = provider_for(&endpoint, &[])
        .synthesize("Dobar dan.")
        .await
        .unwrap();
    assert_eq!(frame.samples, samples);
}

// ── A stream longer than the request timeout ────────────────

use voice_pipes_net::testing::drip_server;

/// One second of audio in ten pieces 100 ms apart, as sample values and as
/// the little-endian bytes of each piece.
fn one_second_in_pieces(rate: usize) -> (Vec<i16>, Vec<Vec<u8>>) {
    let samples: Vec<i16> = (0..rate)
        .map(|i| if i % 2 == 0 { 8000 } else { -8000 })
        .collect();
    let pieces = samples
        .chunks(rate / 10)
        .map(|c| c.iter().flat_map(|s| s.to_le_bytes()).collect())
        .collect();
    (samples, pieces)
}

/// Synthesis streams for as long as the audio lasts: a reply longer than
/// `request_timeout_ms` is read to the end, not cut off at the timeout.
#[tokio::test]
async fn a_stream_longer_than_the_request_timeout_is_read_to_the_end() {
    let (samples, pieces) = one_second_in_pieces(SAMPLE_RATE as usize);
    let head = make_wav_header((samples.len() * 2) as u32);
    let base = drip_server(head, pieces, std::time::Duration::from_millis(100)).await;
    let tts = provider_for(&base, &[("request_timeout_ms", serde_json::json!(300))]);
    let frame = tts.synthesize("hello").await.unwrap();
    assert_eq!(frame.samples, samples);
}

/// Only what the provider reads per synthesis is offered as live: the
/// request timeout is fixed when the HTTP client is built.
#[test]
fn the_request_timeout_is_not_offered_as_live() {
    use voice_pipes_sdk::TtsFactory;
    let cfg = TtsConfig::new("pocket-http")
        .with_voice(Some("alba".into()))
        .with_options(
            [("request_timeout_ms".to_string(), serde_json::json!(5000))]
                .into_iter()
                .collect(),
        );
    let schema = PocketHttpTtsFactory.provider_schema(&cfg);
    let timeout = schema
        .descriptors
        .iter()
        .find(|d| d.key == "request_timeout_ms")
        .expect("described");
    assert!(!timeout.mutable, "{timeout:?}");
}

/// Every option the crate documentation's example offers is one the
/// provider reads: an advertised key it did not read would be refused as
/// unknown when an operator copied it into a config.
#[test]
fn every_documented_option_is_accepted() {
    let doc = include_str!("../lib.rs");
    let mut keys = Vec::new();
    for line in doc.lines() {
        let Some(rest) = line.strip_prefix("//! #") else {
            continue;
        };
        let Some((key, value)) = rest.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !key.chars().all(|c| c.is_ascii_lowercase() || c == '_') || key.is_empty() {
            continue;
        }
        let value: i64 = value
            .split('#')
            .next()
            .unwrap_or_default()
            .trim()
            .parse()
            .expect("a documented number");
        keys.push((key.to_string(), value));
    }
    assert!(
        keys.len() >= 4,
        "the example's options were not found: {keys:?}"
    );
    for (key, value) in keys {
        let cfg = TtsConfig::new("pocket-http").with_options(
            [(key.clone(), serde_json::json!(value))]
                .into_iter()
                .collect(),
        );
        assert!(
            PocketHttpConfig::from_tts_config(&cfg).is_ok(),
            "documented option `{key} = {value}` is refused"
        );
    }
}

/// The real provider against a sidecar that holds its reply for 80 ms:
/// the first frame at the seam arrives no sooner than that.
#[tokio::test]
async fn metric_conformance() {
    let delay = std::time::Duration::from_millis(80);
    let endpoint = slow_sidecar(wav(&speech(0.5)), delay).await;
    let tts = provider_for(&endpoint, &[]);
    let run = move |tx: tokio::sync::mpsc::Sender<voice_pipes_sdk::AudioFrame>,
                    cancel: tokio_util::sync::CancellationToken| async move {
        tts.synthesize_stream(voice_pipes_sdk::SynthesisRequest::new("hello"), tx, cancel)
            .await
    };

    let measured = voice_pipes_sdk::testing::assert_tts_first_frame_conformance(
        run,
        std::time::Duration::from_millis(15),
        delay,
    )
    .await
    .expect("the provider's first frame reflects the sidecar's delay");
    assert!(
        measured.time_to_first_frame >= delay.saturating_sub(std::time::Duration::from_millis(15))
    );
}

#[tokio::test]
async fn concurrent_synthesize_streams_are_serialized_and_cancel_fast() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let body = wav(&speech(0.2));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active_s = Arc::clone(&active);
    let max_s = Arc::clone(&max_active);
    let hits_s = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let active_s = Arc::clone(&active_s);
            let max_s = Arc::clone(&max_s);
            let hits_s = Arc::clone(&hits_s);
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                hits_s.fetch_add(1, Ordering::SeqCst);
                let cur = active_s.fetch_add(1, Ordering::SeqCst) + 1;
                max_s.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                active_s.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    let tts: Arc<dyn TtsProvider> = Arc::from(provider_for(
        &format!("http://{addr}"),
        &[("max_concurrent", serde_json::json!(1))],
    ));
    let (tx1, mut rx1) = tokio::sync::mpsc::channel(16);
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(16);
    let (tx3, _rx3) = tokio::sync::mpsc::channel(16);
    let cancel_3 = tokio_util::sync::CancellationToken::new();
    let cancel_3_trigger = cancel_3.clone();

    let t1 = {
        let tts = Arc::clone(&tts);
        tokio::spawn(async move {
            tts.synthesize_stream(
                voice_pipes_sdk::SynthesisRequest::new("First sentence."),
                tx1,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
        })
    };
    let t2 = {
        let tts = Arc::clone(&tts);
        tokio::spawn(async move {
            tts.synthesize_stream(
                voice_pipes_sdk::SynthesisRequest::new("Second sentence."),
                tx2,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
        })
    };
    let t3 = {
        let tts = Arc::clone(&tts);
        tokio::spawn(async move {
            tts.synthesize_stream(
                voice_pipes_sdk::SynthesisRequest::new("Cancelled while waiting."),
                tx3,
                cancel_3,
            )
            .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    cancel_3_trigger.cancel();

    let (r1, r2, r3) = tokio::join!(t1, t2, t3);
    r1.unwrap().unwrap();
    r2.unwrap().unwrap();
    r3.unwrap().unwrap();
    assert!(rx1.recv().await.is_some());
    assert!(rx2.recv().await.is_some());
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn concurrent_synthesize_streams_run_in_parallel_up_to_max_concurrent() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let body = wav(&speech(0.2));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active_s = Arc::clone(&active);
    let max_s = Arc::clone(&max_active);
    let hits_s = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let active_s = Arc::clone(&active_s);
            let max_s = Arc::clone(&max_s);
            let hits_s = Arc::clone(&hits_s);
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                hits_s.fetch_add(1, Ordering::SeqCst);
                let cur = active_s.fetch_add(1, Ordering::SeqCst) + 1;
                max_s.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                active_s.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    // Default max_concurrent (4) allows multiple sessions to synthesize in parallel;
    // cap explicitly at 2 here to assert both parallelism (>1) and enforcement (<=2).
    let tts: Arc<dyn TtsProvider> = Arc::from(provider_for(
        &format!("http://{addr}"),
        &[("max_concurrent", serde_json::json!(2))],
    ));
    let (tx1, mut rx1) = tokio::sync::mpsc::channel(16);
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(16);
    let (tx3, mut rx3) = tokio::sync::mpsc::channel(16);

    let t1 = {
        let tts = Arc::clone(&tts);
        tokio::spawn(async move {
            tts.synthesize_stream(
                voice_pipes_sdk::SynthesisRequest::new("User one."),
                tx1,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
        })
    };
    let t2 = {
        let tts = Arc::clone(&tts);
        tokio::spawn(async move {
            tts.synthesize_stream(
                voice_pipes_sdk::SynthesisRequest::new("User two."),
                tx2,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
        })
    };
    let t3 = {
        let tts = Arc::clone(&tts);
        tokio::spawn(async move {
            tts.synthesize_stream(
                voice_pipes_sdk::SynthesisRequest::new("User three."),
                tx3,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
        })
    };

    let (r1, r2, r3) = tokio::join!(t1, t2, t3);
    r1.unwrap().unwrap();
    r2.unwrap().unwrap();
    r3.unwrap().unwrap();
    assert!(rx1.recv().await.is_some());
    assert!(rx2.recv().await.is_some());
    assert!(rx3.recv().await.is_some());
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        2,
        "up to max_concurrent=2 sessions should synthesize in parallel"
    );
}

#[tokio::test]
async fn warm_up_runs_once_per_provider_instance() {
    let body = wav(&speech(0.1));
    let (endpoint, hits) = mock_sidecar(vec![body.clone(), body]).await;

    let tts = provider_for(&endpoint, &[]);
    tts.warm_up().await.expect("first warm_up should succeed");
    tts.warm_up()
        .await
        .expect("second warm_up should be a no-op");

    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "subsequent session connects must not re-run sidecar warm-up"
    );
}

#[tokio::test]
async fn warm_up_posts_to_tts_and_drains_wav_without_recording_turn_metrics() {
    let body = wav(&speech(0.1));
    let (endpoint, hits) = mock_sidecar(vec![body]).await;

    let tts = provider_for(&endpoint, &[]);
    tts.warm_up().await.expect("warm_up should succeed");

    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let comp = tts.as_component().expect("component");
    assert_eq!(
        comp.telemetry().processed_total,
        0,
        "warm_up must not inflate turn synthesis request counts"
    );
}

#[tokio::test]
async fn warm_up_fails_on_empty_audio_stream() {
    let (endpoint, _) = mock_sidecar(vec![wav(&[])]).await;
    let tts = provider_for(&endpoint, &[]);
    let err = tts
        .warm_up()
        .await
        .expect_err("empty WAV stream must fail warm_up");
    assert!(matches!(err, TtsError::InferenceFailed(_)), "{err:?}");
}
