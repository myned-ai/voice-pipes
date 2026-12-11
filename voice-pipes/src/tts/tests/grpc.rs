use super::*;

// ── Conversions ─────────────────────────────────────────────

/// What the far side says went wrong decides what the engine does next
/// (retry, back off, give up), so each code keeps its meaning.
#[test]
fn every_status_code_maps_to_the_error_the_engine_acts_on() {
    let network = |code| grpc_to_tts_error(tonic::Status::new(code, "boom"));
    assert!(matches!(
        network(tonic::Code::Unavailable),
        TtsError::NetworkError(m) if m == "boom"
    ));
    assert!(matches!(
        network(tonic::Code::DeadlineExceeded),
        TtsError::NetworkError(_)
    ));
    assert!(matches!(
        network(tonic::Code::Unauthenticated),
        TtsError::AuthError(m) if m == "boom"
    ));
    assert!(matches!(
        network(tonic::Code::ResourceExhausted),
        TtsError::RateLimited { retry_after: None }
    ));
    assert!(matches!(
        network(tonic::Code::InvalidArgument),
        TtsError::ConfigError(m) if m == "boom"
    ));
    for code in [
        tonic::Code::Internal,
        tonic::Code::Unknown,
        tonic::Code::Cancelled,
        tonic::Code::PermissionDenied,
        tonic::Code::Unimplemented,
    ] {
        assert!(
            matches!(network(code), TtsError::InferenceFailed(m) if m.contains("boom")),
            "{code:?}"
        );
    }
}

fn wire_frame(bytes: Vec<u8>, sample_rate: u32) -> proto::AudioFrame {
    proto::AudioFrame {
        samples_i16: bytes,
        sample_rate,
        ..Default::default()
    }
}

#[test]
fn a_frame_decodes_little_endian_samples() {
    let frame = proto_to_audio_frame(wire_frame(vec![0x01, 0x00, 0xFF, 0xFF, 0x00, 0x80], 24_000));
    assert_eq!(frame.samples, [1, -1, i16::MIN]);
    assert_eq!((frame.sample_rate, frame.channels), (24_000, 1));
}

/// A payload from another process is not trusted to be whole: an odd
/// trailing byte is dropped and an empty payload is an empty frame.
#[test]
fn a_malformed_frame_decodes_without_panicking() {
    let odd = proto_to_audio_frame(wire_frame(vec![0x01, 0x00, 0x7F], 16_000));
    assert_eq!(odd.samples, [1]);
    let one = proto_to_audio_frame(wire_frame(vec![0x7F], 16_000));
    assert!(one.samples.is_empty());
    let empty = proto_to_audio_frame(wire_frame(Vec::new(), 0));
    assert!(empty.samples.is_empty());
    assert_eq!(empty.sample_rate, 0);
}

// ── Over the wire ───────────────────────────────────────────

#[cfg(feature = "component-server")]
mod over_the_wire {
    use std::time::Duration;

    use tokio_stream::wrappers::TcpListenerStream;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::grpc::tts_server::{TtsServiceImpl, TtsServiceServer};

    /// What the remote provider does after its first frame.
    #[derive(Clone, Copy)]
    enum Then {
        Finishes,
        Fails,
        Hangs,
    }

    struct Remote(Then);

    fn frame() -> AudioFrame {
        AudioFrame {
            samples: vec![500; 320],
            sample_rate: 16_000,
            channels: 1,
        }
    }

    #[async_trait]
    impl TtsProvider for Remote {
        async fn synthesize(&self, text: &str) -> Result<AudioFrame, TtsError> {
            if text == "fail" {
                return Err(TtsError::InferenceFailed("model fell over".to_string()));
            }
            Ok(frame())
        }

        async fn synthesize_stream(
            &self,
            _req: SynthesisRequest<'_>,
            tx: mpsc::Sender<AudioFrame>,
            cancel: CancellationToken,
        ) -> Result<(), TtsError> {
            let _ = tx.send(frame()).await;
            match self.0 {
                Then::Finishes => {
                    let _ = tx.send(frame()).await;
                    Ok(())
                }
                Then::Fails => Err(TtsError::InferenceFailed("model fell over".to_string())),
                Then::Hangs => {
                    cancel.cancelled().await;
                    Ok(())
                }
            }
        }

        fn sample_rate(&self) -> u32 {
            16_000
        }

        fn name(&self) -> &'static str {
            "remote-fake"
        }
    }

    async fn client_for(then: Then) -> GrpcTtsProvider {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
        let schema = vec![crate::api::param_schema::ParamDescriptor::mutable_float(
            "speed", "Speed", "", 0.5, 2.0,
        )];
        let service = TtsServiceImpl::new(Arc::new(Remote(then)), schema, serde_json::Map::new());
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(TtsServiceServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        GrpcTtsProvider::connect(&endpoint).await.expect("connect")
    }

    fn telemetry(client: &GrpcTtsProvider) -> crate::component::ComponentTelemetry {
        client.as_component().expect("a component").telemetry()
    }

    #[tokio::test]
    async fn the_client_takes_its_name_rate_and_schema_from_the_remote() {
        let client = client_for(Then::Finishes).await;
        assert_eq!(client.name(), "remote-fake");
        assert_eq!(client.sample_rate(), 16_000);
        let component = client.as_component().expect("a component");
        assert_eq!(component.id(), "tts:grpc:remote-fake");
        let schema = component.dynamic_schema().expect("a schema");
        assert_eq!(schema.len(), 1);
        let speed = schema.first().expect("speed");
        assert_eq!(speed.key, "speed");
        assert!(speed.mutable);
        let bounds = speed.constraints.as_ref().expect("bounds");
        assert_eq!((bounds.min, bounds.max), (Some(0.5), Some(2.0)));
    }

    #[tokio::test]
    async fn a_finished_stream_delivers_every_frame_and_counts_one_success() {
        let client = client_for(Then::Finishes).await;
        let (tx, mut rx) = mpsc::channel(8);
        client
            .synthesize_stream(SynthesisRequest::new("hello"), tx, CancellationToken::new())
            .await
            .expect("synthesised");
        let mut frames = 0;
        while let Some(frame) = rx.recv().await {
            assert_eq!(frame.samples.len(), 320);
            frames += 1;
        }
        assert_eq!(frames, 2);
        let seen = telemetry(&client);
        assert_eq!((seen.processed_total, seen.errors_total), (1, 0));
    }

    /// A remote failure after the first frame is an error to the caller
    /// and one error on the component, never a short success.
    #[tokio::test]
    async fn a_failure_mid_stream_is_an_error_and_counted_as_one() {
        let client = client_for(Then::Fails).await;
        let (tx, mut rx) = mpsc::channel(8);
        let result = client
            .synthesize_stream(SynthesisRequest::new("hello"), tx, CancellationToken::new())
            .await;
        assert!(result.is_err(), "a cut-off stream was reported as whole");
        let mut frames = 0;
        while rx.recv().await.is_some() {
            frames += 1;
        }
        assert!(frames <= 1, "{frames} frames from a provider that sent one");
        let seen = telemetry(&client);
        assert_eq!((seen.processed_total, seen.errors_total), (0, 1));
        assert!(seen.last_error.is_some());
    }

    /// A barge-in is neither a success nor a failure: it returns at once
    /// and leaves no latency sample behind.
    #[tokio::test]
    async fn a_cancelled_stream_returns_and_is_not_a_sample() {
        let client = client_for(Then::Hangs).await;
        let (tx, mut rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let call = tokio::spawn(async move {
            let result = client
                .synthesize_stream(SynthesisRequest::new("hello"), tx, cancel)
                .await;
            (result, client)
        });
        assert!(rx.recv().await.is_some(), "the first frame arrives");
        stop.cancel();
        let (result, client) = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the call returns once cancelled")
            .expect("no panic");
        result.expect("a cancelled synthesis is not an error");
        let seen = telemetry(&client);
        assert_eq!((seen.processed_total, seen.errors_total), (0, 0));
        assert_eq!(seen.latency_ms.max, 0);
    }

    /// A consumer that went away ends the call instead of leaving it
    /// reading a stream nobody hears.
    #[tokio::test]
    async fn a_consumer_that_left_ends_the_call() {
        let client = client_for(Then::Hangs).await;
        let (tx, rx) = mpsc::channel(8);
        drop(rx);
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.synthesize_stream(SynthesisRequest::new("hello"), tx, CancellationToken::new()),
        )
        .await
        .expect("the call returns once nobody is listening");
        result.expect("a consumer leaving is not a provider error");
    }

    #[tokio::test]
    async fn the_unary_call_returns_audio_or_the_remote_error() {
        let client = client_for(Then::Finishes).await;
        let audio = client.synthesize("hello").await.expect("audio");
        assert_eq!((audio.samples.len(), audio.sample_rate), (320, 16_000));
        assert!(client.synthesize("fail").await.is_err());
        let seen = telemetry(&client);
        assert_eq!((seen.processed_total, seen.errors_total), (1, 1));
    }

    /// Nothing listening is a connect error within the connect timeout,
    /// not a hang at start-up.
    #[tokio::test]
    async fn connecting_to_nothing_fails_within_the_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
        drop(listener);
        let result = tokio::time::timeout(
            crate::grpc::client::CONNECT_TIMEOUT + Duration::from_secs(2),
            GrpcTtsProvider::connect(&endpoint),
        )
        .await
        .expect("connect gives up by its own timeout");
        assert!(result.is_err());
    }
}
