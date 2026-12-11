use super::*;

fn interrupted(utterance_id: u32) -> PipelineEvent {
    PipelineEvent::Interrupted {
        utterance_id,
        trigger: crate::pipeline::events::InterruptionTrigger::ServerVad,
        played_ms: None,
    }
}

/// The fault this module exists for: events carry no session id, so on a
/// shared channel one session's recorder saw another's turns.
#[tokio::test]
async fn one_session_never_sees_another_sessions_events() {
    let observers = broadcast::channel(CAPACITY).0;
    let a = session_event_channel(None, &observers);
    let b = session_event_channel(None, &observers);
    let mut a_rx = a.subscribe();
    let mut b_rx = b.subscribe();

    a.send(interrupted(1)).unwrap();
    b.send(interrupted(2)).unwrap();

    assert!(matches!(
        a_rx.try_recv(),
        Ok(PipelineEvent::Interrupted {
            utterance_id: 1,
            ..
        })
    ));
    assert!(
        a_rx.try_recv().is_err(),
        "session A received an event that session B sent"
    );
    assert!(matches!(
        b_rx.try_recv(),
        Ok(PipelineEvent::Interrupted {
            utterance_id: 2,
            ..
        })
    ));
    assert!(b_rx.try_recv().is_err());
}

/// The recorder must end with its session. On the shared channel it never
/// did, and kept appending later sessions' events to a finished capture.
#[tokio::test]
async fn the_recorder_stops_when_the_session_does() {
    let dir_scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_scratch
        .path()
        .join(format!("vp-sess-ev-{}", uuid::Uuid::new_v4()));
    let store: std::sync::Arc<dyn crate::audit::store::AuditStore> =
        std::sync::Arc::new(crate::audit::store::LocalFsAuditStore::new(dir.clone()));
    let sink = StreamingAuditSink::spawn_with_budget(store, "s".into(), 64, 0);

    let (tx, rx) = broadcast::channel(CAPACITY);
    let observers = broadcast::channel(CAPACITY).0;
    let task = tokio::spawn(record_session_events(rx, Some(sink), observers));
    tx.send(interrupted(1)).unwrap();
    drop(tx); // the session ends: its last sender goes away

    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("the recorder outlived its session")
        .expect("recorder task panicked");
    let _ = std::fs::remove_dir_all(dir);
}

/// Something watching the whole worker still sees every session, which is
/// what the worker-wide channel is for -- it is only recording from it
/// that was wrong.
#[tokio::test]
async fn observers_of_the_worker_still_see_each_session() {
    let observers = broadcast::channel(CAPACITY).0;
    let mut watching = observers.subscribe();
    let a = session_event_channel(None, &observers);
    let b = session_event_channel(None, &observers);
    a.send(interrupted(1)).unwrap();
    b.send(interrupted(2)).unwrap();

    let mut seen = Vec::new();
    for _ in 0..2 {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), watching.recv())
            .await
            .expect("an event was not relayed")
            .unwrap();
        if let PipelineEvent::Interrupted { utterance_id, .. } = ev {
            seen.push(utterance_id);
        }
    }
    seen.sort_unstable();
    assert_eq!(seen, vec![1, 2]);
}
