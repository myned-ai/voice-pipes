use super::*;

#[test]
fn test_perfect_rollout_reward() {
    let weights = GymRewardWeights::default();
    let eval = TaskEvaluation::success("Task completed");
    let reward = GymRewardBreakdown::compute(
        &weights,
        &eval,
        Some(1.0),   // perfect slot accuracy
        Some(0.5),   // good conversational flow
        Some(380.0), // 380ms TTFA (under 500ms budget)
        Some(120),   // 120ms barge-in reaction (under 200ms budget)
    );

    assert_eq!(reward.task_reward, 1.0);
    assert_eq!(reward.slot_reward, 0.5);
    assert_eq!(reward.turn_reward, 0.1); // 0.5 * 0.2
    assert_eq!(reward.latency_penalty, 0.0);
    assert_eq!(reward.barge_in_penalty, 0.0);
    assert!((reward.total_reward - 1.6).abs() < 1e-4);
}

#[test]
fn test_penalized_slow_rollout_reward() {
    let weights = GymRewardWeights::default();
    let eval = TaskEvaluation::failure("No transfer executed");
    let reward = GymRewardBreakdown::compute(
        &weights,
        &eval,
        Some(0.0),
        Some(0.0),
        Some(1000.0), // 500ms excess latency -> 500 * 0.002 = 1.0 penalty
        Some(400),    // 200ms excess overrun -> 200 * 0.005 = 1.0 penalty
    );

    assert_eq!(reward.task_reward, 0.0);
    assert_eq!(reward.slot_reward, 0.0);
    assert_eq!(reward.latency_penalty, 1.0);
    assert_eq!(reward.barge_in_penalty, 1.0);
    assert!((reward.total_reward - (-2.0)).abs() < 1e-4);
}

#[test]
fn unmeasured_terms_add_nothing() {
    let weights = GymRewardWeights::default();
    let eval = TaskEvaluation::success("Task completed");
    let reward = GymRewardBreakdown::compute(&weights, &eval, None, None, None, None);

    assert_eq!(reward.task_reward, 1.0);
    assert_eq!(reward.slot_reward, 0.0);
    assert_eq!(reward.turn_reward, 0.0);
    assert_eq!(reward.total_reward, 1.0);
}
