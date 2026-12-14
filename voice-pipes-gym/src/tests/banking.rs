use super::*;
use std::time::Instant;

#[test]
fn test_banking_tools_declared() {
    let env = BankingTaskEnv::new_default();
    let tools = env.tools();
    assert_eq!(tools.len(), 3);
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"get_balance"));
    assert!(names.contains(&"transfer_funds"));
    assert!(names.contains(&"lock_card"));
}

#[test]
fn test_get_balance_execution() {
    let mut env = BankingTaskEnv::new_default();
    let call = ClientToolCall::new("c1", "get_balance", json!({"account": "checking"}));
    let res = env.execute(&call).expect("success");
    assert_eq!(res["balance"], 1250.0);
}

#[test]
fn test_transfer_success_and_goal_verification() {
    let mut env = BankingTaskEnv::new_default();
    let call = ClientToolCall::new(
        "c2",
        "transfer_funds",
        json!({"from_account": "checking", "to_account": "savings", "amount": 250.0}),
    );

    let res = env.execute(&call).expect("transfer succeeded");
    assert_eq!(res["status"], "success");
    assert_eq!(env.get_balance("checking"), Some(1000.0));
    assert_eq!(env.get_balance("savings"), Some(5650.0));

    let goal = BankingGoal::Transfer {
        from_account: "checking".to_string(),
        to_account: "savings".to_string(),
        expected_amount: 250.0,
    };
    let eval = env.verify_goal(&goal);
    assert!(eval.success);
    assert!((eval.score - 1.0).abs() < 1e-4);
}

#[test]
fn test_insufficient_funds() {
    let mut env = BankingTaskEnv::new_default();
    let call = ClientToolCall::new(
        "c3",
        "transfer_funds",
        json!({"from_account": "checking", "to_account": "savings", "amount": 99999.0}),
    );
    let err = env.execute(&call).unwrap_err();
    assert!(err.contains("Insufficient funds"));
}

#[test]
fn test_lock_card_and_verification() {
    let mut env = BankingTaskEnv::new_default();
    assert!(!env.is_card_locked("4821"));

    let call = ClientToolCall::new("c4", "lock_card", json!({"card_last4": "4821"}));
    let res = env.execute(&call).expect("card locked");
    assert_eq!(res["status"], "locked");
    assert!(env.is_card_locked("4821"));

    let goal = BankingGoal::LockCard {
        card_last4: "4821".to_string(),
    };
    let eval = env.verify_goal(&goal);
    assert!(eval.success);
}

#[test]
fn test_microsecond_reset_latency() {
    let mut env = BankingTaskEnv::new_default();

    // Mutate state with several actions
    let call_transfer = ClientToolCall::new(
        "c1",
        "transfer_funds",
        json!({"from_account": "checking", "to_account": "savings", "amount": 100.0}),
    );
    let call_lock = ClientToolCall::new("c2", "lock_card", json!({"card_last4": "4821"}));

    env.execute(&call_transfer).unwrap();
    env.execute(&call_lock).unwrap();

    assert_eq!(env.get_balance("checking"), Some(1150.0));
    assert!(env.is_card_locked("4821"));

    // Measure reset time over 1,000 iterations
    let start = Instant::now();
    for _ in 0..1000 {
        env.reset();
    }
    let elapsed = start.elapsed();

    // State must be completely restored
    assert_eq!(env.get_balance("checking"), Some(1250.0));
    assert!(!env.is_card_locked("4821"));
    assert!(env.transactions().is_empty());

    // 1,000 in-memory resets must take < 5ms (averaging < 5µs per reset)
    assert!(
        elapsed.as_millis() < 5,
        "1,000 resets took {elapsed:?} (expected < 5ms)"
    );
}
