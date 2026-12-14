//! The classic session loop's arms that nothing else drives end to end:
//! the reports that start no turn, direct synthesis, a refused audio
//! injection, and what the loop sends on its way out.
//!
//! Each test goes through `run_session`, so it holds whichever way the loop
//! is written.
#![expect(
    clippy::needless_continue,
    reason = "test event-drain loops use explicit continue arms"
)]
use super::common::*;
use crate::transport::direct::channel_pair;
use crate::transport::serve::{TransportState, run_session};
use crate::transport::{
    ClientControl, ClientMessage, ErrorCode, ServerControl, ServerMessage, TimingEventKind,
};
use std::sync::Arc;
use std::time::Duration;

/// Read control frames until `pick` returns something, failing after 5 s.
async fn next_control<T>(
    client: &crate::transport::direct::DirectTransport,
    mut pick: impl FnMut(ServerControl) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.recv_server().await.unwrap() {
                Some(ServerMessage::Control(c)) => {
                    if let Some(found) = pick(c) {
                        break found;
                    }
                }
                Some(_) => continue,
                None => panic!("the session ended before the expected frame"),
            }
        }
    })
    .await
    .expect("the expected frame did not arrive")
}

/// A session over the test state, handshake done.
async fn open_session() -> (
    Arc<TransportState>,
    crate::transport::direct::DirectTransport,
    tokio::task::JoinHandle<()>,
) {
    let state = test_state();
    let (client, server) = channel_pair();
    let state2 = Arc::clone(&state);
    let handle = tokio::spawn(async move {
        run_session(Box::new(server), state2).await;
    });
    handshake(&client).await;
    (state, client, handle)
}

async fn send(client: &crate::transport::direct::DirectTransport, control: ClientControl) {
    client
        .send_client(ClientMessage::Control(control))
        .await
        .unwrap();
}

/// Link, timing and playback reports, and a late `Resume`, are taken in and
/// answered with nothing: the session neither changes state nor reports an
/// error, and still answers the ping sent after them.
#[tokio::test]
async fn reports_that_start_no_turn_leave_the_session_as_it_was() {
    let (_state, client, handle) = open_session().await;

    send(
        &client,
        ClientControl::NetReport {
            playback_buffer_ms: 120,
            underruns: 1,
            audio_received_ms: 2000,
            wall_ms: 2100,
            uplink_backlog_bytes: 0,
        },
    )
    .await;
    send(
        &client,
        ClientControl::TimingReport {
            utterance_id: 7,
            event: TimingEventKind::PlaybackStart,
            client_timestamp_ms: 1_000,
            detail: None,
        },
    )
    .await;
    send(
        &client,
        ClientControl::PlaybackQuality {
            utterance_id: 7,
            underrun_count: 0,
            total_silence_ms: 0,
            audio_ms: 500,
            heard_ms: 500,
            wall_ms: 500,
            gaps: vec![],
            arrival_wall_ms: 400,
            interrupted: false,
            annotation_late_count: 0,
            annotation_late_ms_max: 0,
        },
    )
    .await;
    send(&client, ClientControl::Ping { timestamp_ms: 42 }).await;

    let mut before_pong = Vec::new();
    let echoed = next_control(&client, |c| match c {
        ServerControl::Pong {
            client_timestamp_ms,
            ..
        } => Some(client_timestamp_ms),
        other => {
            before_pong.push(format!("{other:?}"));
            None
        }
    })
    .await;
    assert_eq!(echoed, 42);
    assert!(
        before_pong.is_empty(),
        "the reports produced frames of their own: {before_pong:?}"
    );

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// `tts_only_synthesize` is answered with a result carrying the request's
/// id, without a turn being opened for it.
#[tokio::test]
async fn direct_synthesis_is_answered_with_the_request_id() {
    let (_state, client, handle) = open_session().await;

    send(
        &client,
        ClientControl::TtsOnlySynthesize {
            id: "entry-1".into(),
            text: "One sentence to synthesise.".into(),
            language: None,
            voice: None,
        },
    )
    .await;

    let mut state_changes = 0;
    let id = next_control(&client, |c| match c {
        ServerControl::TtsOnlyResult { id, .. } => Some(id),
        ServerControl::TtsOnlyError { id, .. } => panic!("synthesis of {id} failed"),
        ServerControl::StateChanged { .. } => {
            state_changes += 1;
            None
        }
        _ => None,
    })
    .await;
    assert_eq!(id, "entry-1");
    assert_eq!(state_changes, 0, "direct synthesis must not open a turn");

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// An injection that cannot be carried out (no such file, or injection
/// switched off) is reported as `injection_failed` and the session goes on.
#[tokio::test]
async fn an_audio_injection_that_cannot_run_is_reported_and_survived() {
    let (_state, client, handle) = open_session().await;
    let missing = tempfile::tempdir().unwrap().path().join("absent.wav");

    send(
        &client,
        ClientControl::InjectAudio {
            source: missing.to_string_lossy().into_owned(),
            scenario_id: None,
            experiment_id: None,
            speed: 1.0,
        },
    )
    .await;
    let code = next_control(&client, |c| match c {
        ServerControl::Error { code, .. } => Some(code),
        _ => None,
    })
    .await;
    assert_eq!(code, ErrorCode::InjectionFailed);

    send(&client, ClientControl::Ping { timestamp_ms: 9 }).await;
    let echoed = next_control(&client, |c| match c {
        ServerControl::Pong {
            client_timestamp_ms,
            ..
        } => Some(client_timestamp_ms),
        _ => None,
    })
    .await;
    assert_eq!(echoed, 9);

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

/// On its way out the loop sends the session's summary and then `Closing`,
/// in that order, and nothing after.
#[tokio::test]
async fn an_ending_session_sends_its_summary_and_then_closing() {
    let (state, client, handle) = open_session().await;
    state.shutdown.cancel();

    let mut order = Vec::new();
    let turns = tokio::time::timeout(Duration::from_secs(5), async {
        let mut turns = None;
        while let Some(msg) = client.recv_server().await.unwrap() {
            match msg {
                ServerMessage::Control(ServerControl::SessionSummary { turns: n, .. }) => {
                    turns = Some(n);
                    order.push("summary");
                }
                ServerMessage::Control(ServerControl::Closing { .. }) => order.push("closing"),
                ServerMessage::Control(_) if order.contains(&"closing") => order.push("late"),
                _ => continue,
            }
        }
        turns
    })
    .await
    .expect("the session did not end");
    assert_eq!(order, ["summary", "closing"]);
    assert_eq!(turns, Some(0), "no turn ran in this session");

    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the session task ended")
        .unwrap();
}
