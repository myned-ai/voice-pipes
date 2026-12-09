use super::*;

#[test]
fn active_runs_emits_snapshot_and_cancels() {
    let runs = ActiveRuns::new();
    let handle = runs.register("exp-1");
    assert!(!handle.is_cancelled());

    let ev = RunProgressEvent {
        experiment_id: "exp-1".into(),
        phase: RunPhase::EntryDone,
        variant_id: Some("v1".into()),
        variant_name: Some("Base".into()),
        variant_index: 1,
        variants_total: 2,
        scenario_id: Some("s1".into()),
        rep: 1,
        reps_total: 3,
        entry_id: Some("e1".into()),
        completed_steps: 1,
        total_steps: 6,
        ttfb_ms: Some(120),
        rtf: Some(0.45),
        message: None,
    };
    handle.emit(ev);

    let (snap, mut rx) = runs.subscribe("exp-1").expect("subscribed");
    assert_eq!(
        snap.as_ref().and_then(|s| s.entry_id.as_deref()),
        Some("e1")
    );
    assert_eq!(snap.as_ref().map(|s| s.completed_steps), Some(1));

    let ev2 = RunProgressEvent {
        experiment_id: "exp-1".into(),
        phase: RunPhase::Completed,
        variant_id: None,
        variant_name: None,
        variant_index: 2,
        variants_total: 2,
        scenario_id: None,
        rep: 3,
        reps_total: 3,
        entry_id: None,
        completed_steps: 6,
        total_steps: 6,
        ttfb_ms: None,
        rtf: None,
        message: None,
    };
    handle.emit(ev2);
    let received = rx.try_recv().expect("received live event");
    assert!(received.is_terminal());

    assert!(runs.cancel("exp-1"));
    assert!(handle.is_cancelled());
    runs.remove("exp-1");
    assert!(!runs.cancel("exp-1"));
}
