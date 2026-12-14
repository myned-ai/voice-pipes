use super::*;

fn settings(after_ms: u64, repeat_ms: Option<u64>, phrases: &[&str]) -> ToolWaitSettings {
    ToolWaitSettings {
        after_ms,
        repeat_ms,
        phrases: phrases.iter().map(|p| (*p).to_string()).collect(),
    }
}

const MS: Duration = Duration::from_millis(1);

#[test]
fn off_without_settings() {
    let mut wait = ToolWait::from_config(None);
    let now = Instant::now();
    wait.arm(now, true, true);
    assert!(wait.deadline.is_none());
    assert!(wait.fire(now).is_none());
}

#[test]
fn first_phrase_is_due_after_the_configured_silence() {
    let cfg = settings(2000, None, &["One moment."]);
    let mut wait = ToolWait::from_config(Some(&cfg));
    let t0 = Instant::now();
    wait.arm(t0, true, true);
    assert_eq!(wait.deadline, Some(t0 + 2000 * MS));
    // Re-arming while idle keeps the deadline where it was.
    wait.arm(t0 + 500 * MS, true, true);
    assert_eq!(wait.deadline, Some(t0 + 2000 * MS));

    let phrase = wait.fire(t0 + 2000 * MS).expect("a phrase");
    assert_eq!(phrase.text, "One moment.");
    assert_eq!(phrase.index, 0);
    assert_eq!(phrase.waited, 2000 * MS);
    assert_eq!(phrase.silence, 2000 * MS);
    assert_eq!(wait.phrases_sent(), 1);
}

#[test]
fn speaking_holds_the_countdown_and_silence_restarts_it() {
    let cfg = settings(1000, Some(3000), &["One moment.", "Still on it."]);
    let mut wait = ToolWait::from_config(Some(&cfg));
    let t0 = Instant::now();
    wait.arm(t0, true, true);
    // The agent says something of its own: no phrase while it speaks.
    wait.arm(t0 + 200 * MS, true, false);
    assert!(wait.deadline.is_none());
    // Quiet again: the silence is counted from now, not from the call.
    wait.arm(t0 + 1500 * MS, true, true);
    assert_eq!(wait.deadline, Some(t0 + 2500 * MS));
    let first = wait.fire(t0 + 2500 * MS).expect("first phrase");
    assert_eq!(first.waited, 2500 * MS);
    assert_eq!(first.silence, 1000 * MS);

    // While the phrase itself is spoken the countdown is held; once it is
    // over the next phrase is `repeat_ms` of silence away.
    wait.arm(t0 + 2600 * MS, true, false);
    assert!(wait.deadline.is_none());
    wait.arm(t0 + 4000 * MS, true, true);
    assert_eq!(wait.deadline, Some(t0 + 7000 * MS));
    let second = wait.fire(t0 + 7000 * MS).expect("second phrase");
    assert_eq!(second.text, "Still on it.");
    assert_eq!(second.index, 1);

    // The phrases are spent: silence no longer arms anything.
    wait.arm(t0 + 8000 * MS, true, true);
    assert!(wait.deadline.is_none());
    assert!(wait.fire(t0 + 9000 * MS).is_none());
}

#[test]
fn without_repeat_only_the_first_phrase_is_spoken() {
    let cfg = settings(1000, None, &["One moment.", "Still on it."]);
    let mut wait = ToolWait::from_config(Some(&cfg));
    let t0 = Instant::now();
    wait.arm(t0, true, true);
    wait.fire(t0 + 1000 * MS).expect("first phrase");
    wait.arm(t0 + 2000 * MS, true, true);
    assert!(wait.deadline.is_none());
}

#[test]
fn the_result_ends_the_wait_and_the_next_call_starts_afresh() {
    let cfg = settings(1000, Some(1000), &["One moment."]);
    let mut wait = ToolWait::from_config(Some(&cfg));
    let t0 = Instant::now();
    wait.arm(t0, true, true);
    wait.fire(t0 + 1000 * MS).expect("first phrase");
    assert_eq!(wait.phrases_sent(), 1);
    // The result came back: nothing in flight.
    wait.arm(t0 + 1500 * MS, false, true);
    assert!(wait.deadline.is_none());
    assert_eq!(wait.phrases_sent(), 0);
    // A later call waits the full `after_ms` again and may say the phrase again.
    wait.arm(t0 + 5000 * MS, true, true);
    assert_eq!(wait.deadline, Some(t0 + 6000 * MS));
    let phrase = wait.fire(t0 + 6000 * MS).expect("phrase for the new call");
    assert_eq!(phrase.waited, 1000 * MS);
}
