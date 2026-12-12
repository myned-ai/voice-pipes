use super::*;

#[test]
fn test_find_and_book_slot() {
    let mut env = ClinicBookingTaskEnv::new_default();

    let find = ClientToolCall::new(
        "c1",
        "find_slots",
        json!({"doctor": "Dr. Smith", "date": "2026-11-04"}),
    );
    let res = env.execute(&find).expect("find slots");
    assert_eq!(res["count"], 2);

    let book = ClientToolCall::new(
        "c2",
        "book_appointment",
        json!({
            "doctor": "Dr. Smith",
            "date": "2026-11-04",
            "time": "14:00",
            "patient_name": "Carol Danvers"
        }),
    );
    let book_res = env.execute(&book).expect("book slot");
    assert_eq!(book_res["status"], "confirmed");

    let goal = ClinicGoal::AppointmentBooked {
        doctor: "Dr. Smith".to_string(),
        date: "2026-11-04".to_string(),
        time: "14:00".to_string(),
        patient_name: "Carol Danvers".to_string(),
    };
    let eval = env.verify_goal(&goal);
    assert!(eval.success);
}

#[test]
fn test_cannot_double_book_same_slot() {
    let mut env = ClinicBookingTaskEnv::new_default();

    let book1 = ClientToolCall::new(
        "c1",
        "book_appointment",
        json!({
            "doctor": "Dr. Smith",
            "date": "2026-11-04",
            "time": "10:00",
            "patient_name": "Patient A"
        }),
    );
    env.execute(&book1).expect("book 1");

    let book2 = ClientToolCall::new(
        "c2",
        "book_appointment",
        json!({
            "doctor": "Dr. Smith",
            "date": "2026-11-04",
            "time": "10:00",
            "patient_name": "Patient B"
        }),
    );
    let err = env.execute(&book2).unwrap_err();
    assert!(err.contains("not available"));
}
