//! How a classic session reports its own ending: one variant per way out,
//! so the caller matches on a type and reads no message.
use super::common::*;
use crate::transport::direct::{DirectTransport, channel_pair};
use crate::transport::serve::TransportState;
use crate::transport::serve::outcome::{SessionEnd, SessionError, SessionOutcome};
use crate::transport::serve::runner::run_session_inner;
use crate::transport::{ClientControl, ClientMessage, SessionConfig};
use std::sync::Arc;
use std::time::Duration;

/// Run a session to its end and return what it reported.
fn start(
    state: &Arc<TransportState>,
) -> (DirectTransport, tokio::task::JoinHandle<SessionOutcome>) {
    let (client, server) = channel_pair();
    let state = Arc::clone(state);
    let handle =
        tokio::spawn(async move { Box::pin(run_session_inner(Box::new(server), &state)).await });
    (client, handle)
}

async fn outcome(handle: tokio::task::JoinHandle<SessionOutcome>) -> SessionOutcome {
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("the session did not end")
        .expect("the session task panicked")
}

/// Keep reading so the session's sends never wait on a full channel.
fn drain(client: DirectTransport) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move { while let Ok(Some(_)) = client.recv_server().await {} })
}

#[tokio::test]
async fn a_client_that_leaves_before_the_handshake_is_no_session() {
    let state = test_state();
    let (client, handle) = start(&state);
    drop(client);
    let got = outcome(handle).await;
    assert!(got.session_id.is_none());
    assert_eq!(
        got.result.expect("not an error").end,
        SessionEnd::NoHandshake
    );
}

#[tokio::test]
async fn a_client_that_closes_ends_the_session_as_client_closed_with_its_tags() {
    let state = test_state();
    let (client, handle) = start(&state);
    let cfg = SessionConfig {
        tags: vec!["checkout".into()],
        ..SessionConfig::default()
    };
    client
        .send_client(ClientMessage::Control(ClientControl::Configure(cfg)))
        .await
        .unwrap();
    // `SessionReady`, then the first `Listening`: the loop is running.
    for _ in 0..2 {
        client.recv_server().await.unwrap().expect("a setup frame");
    }
    drop(client);
    let got = outcome(handle).await;
    assert!(got.session_id.is_some());
    let done = got.result.expect("not an error");
    assert_eq!(done.end, SessionEnd::ClientClosed);
    assert_eq!(done.tags, ["checkout"]);
}

#[tokio::test]
async fn a_worker_shutting_down_ends_the_session_as_worker_shutdown() {
    let state = test_state();
    let (client, handle) = start(&state);
    handshake(&client).await;
    state.shutdown.cancel();
    let reader = drain(client);
    let got = outcome(handle).await;
    assert_eq!(
        got.result.expect("not an error").end,
        SessionEnd::WorkerShutdown
    );
    reader.abort();
}

#[tokio::test]
async fn a_mode_the_worker_cannot_serve_is_a_missing_provider_error() {
    let state = test_state_opts(true, false);
    let (client, handle) = start(&state);
    client
        .send_client(ClientMessage::Control(ClientControl::Configure(
            SessionConfig::default(),
        )))
        .await
        .unwrap();
    let reader = drain(client);
    let got = outcome(handle).await;
    assert!(got.session_id.is_some(), "the handshake created a session");
    let err = got.result.expect_err("the session was refused");
    assert!(
        matches!(err, SessionError::MissingProvider { needs, .. } if needs.contains("TTS")),
        "got {err:?}"
    );
    assert_eq!(err.kind(), "missing_provider");
    reader.abort();
}

#[tokio::test]
async fn an_audio_pipeline_that_cannot_be_built_is_a_setup_error() {
    let state = test_state_customised(true, true, None, |state| {
        let config = Arc::get_mut(&mut state.config).expect("the config is not shared yet");
        if let Some(turn) = config.turn_detection.as_mut() {
            turn.mode = "no-such-detector".into();
        }
    });
    let (client, handle) = start(&state);
    client
        .send_client(ClientMessage::Control(ClientControl::Configure(
            SessionConfig::default(),
        )))
        .await
        .unwrap();
    let reader = drain(client);
    let got = outcome(handle).await;
    let err = got.result.expect_err("setup failed");
    assert!(matches!(err, SessionError::Setup(_)), "got {err:?}");
    reader.abort();
}
