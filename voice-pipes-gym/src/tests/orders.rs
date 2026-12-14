use super::*;

#[test]
fn test_order_lookup_and_update() {
    let mut env = OrderSupportTaskEnv::new_default();

    let lookup = ClientToolCall::new("c1", "lookup_order", json!({"order_id": "b482"}));
    let res = env.execute(&lookup).expect("lookup succeeded");
    assert_eq!(res["order_id"], "B482");
    assert_eq!(res["status"], "processing");

    let update = ClientToolCall::new(
        "c2",
        "update_shipping_address",
        json!({"order_id": "B482", "new_address": "789 Pine Ave, Seattle"}),
    );
    let update_res = env.execute(&update).expect("update succeeded");
    assert_eq!(update_res["status"], "success");

    let goal = OrderGoal::AddressUpdated {
        order_id: "B482".to_string(),
        expected_address: "789 Pine Ave, Seattle".to_string(),
    };
    let eval = env.verify_goal(&goal);
    assert!(eval.success);
}

#[test]
fn test_cannot_update_shipped_order() {
    let mut env = OrderSupportTaskEnv::new_default();

    let update = ClientToolCall::new(
        "c3",
        "update_shipping_address",
        json!({"order_id": "K901", "new_address": "999 New Road"}),
    );
    let err = env.execute(&update).unwrap_err();
    assert!(err.contains("already shipped"));
}
