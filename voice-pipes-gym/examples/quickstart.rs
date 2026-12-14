//! Voice Pipes Gym — 5-minute standalone Quickstart example.
//!
//! Demonstrates in-memory RL task environment interaction, text-level
//! disfluency perturbation, atomic state verification, composite reward
//! scoring, and a measured reset time. Everything it prints is measured or
//! computed in this process; nothing is a quoted figure.
//!
//! Run with:
//! ```sh
//! cargo run -p voice-pipes-gym --example quickstart
//! ```

#![forbid(unsafe_code)]

use std::time::Instant;

use voice_pipes_gym::{
    AdversaryConfig, BankingGoal, BankingTaskEnv, ClientToolCall, ClinicBookingTaskEnv, ClinicGoal,
    DisfluencyAdversary, GymRewardBreakdown, GymRewardWeights, OrderGoal, OrderSupportTaskEnv,
    TaskEnvironment,
};

fn main() {
    println!("=== Voice Pipes Gym: Quickstart ===\n");

    // ── 1. Banking Task Environment ──────────────────────────────
    println!("--- Domain 1: Banking & Transfers ---");
    let mut banking_env = BankingTaskEnv::new_default();
    println!("Environment: {}", banking_env.name());

    // Tools exposed to the voice agent
    let tools = banking_env.tools();
    println!("Available client tools ({}):", tools.len());
    for t in &tools {
        let name = &t.name;
        let desc = &t.description;
        println!("  - {name}: {desc}");
    }

    // Disfluency adversary: hesitation fillers and a spoken self-correction
    // of the first number, applied to the text of the utterance.
    let adversary = DisfluencyAdversary::new(AdversaryConfig {
        hesitation_rate: 0.5,
        self_correction_rate: 1.0,
        attempt_barge_in: false,
        barge_in_delay_ms: 400,
    });
    let raw_intent = "Transfer 250 dollars from checking to savings";
    let spoken_prompt = adversary.perturb_prompt(raw_intent, 42);
    println!("\nCaller Spoken Utterance:\n  \"{spoken_prompt}\"");

    // Simulated voice agent receives speech and calls tool:
    let call = ClientToolCall::new(
        "call_transfer_1",
        "transfer_funds",
        serde_json::json!({
            "from_account": "checking",
            "to_account": "savings",
            "amount": 250.0
        }),
    );
    let tool_result = banking_env
        .execute(&call)
        .expect("Tool execution must succeed");
    println!("Tool Execution Result: {tool_result}");

    // Ground-truth verification against target goal
    let goal = BankingGoal::Transfer {
        from_account: "checking".to_string(),
        to_account: "savings".to_string(),
        expected_amount: 250.0,
    };
    let evaluation = banking_env.verify_goal(&goal);
    println!(
        "Goal Evaluation: success={}, score={:.2}",
        evaluation.success, evaluation.score
    );
    println!("Detail: {}", evaluation.message);

    // Composite reward. This example has no live agent, so there is no
    // measured latency, slot accuracy or cadence: those terms are `None`
    // and the reward is the verified task outcome alone.
    let weights = GymRewardWeights::default();
    let reward = GymRewardBreakdown::compute(&weights, &evaluation, None, None, None, None);
    println!("Reward Breakdown:");
    println!("  - Task Reward:    +{:.2}", reward.task_reward);
    println!("  - Slot Reward:    +{:.2}", reward.slot_reward);
    println!("  - Turn Reward:    +{:.2}", reward.turn_reward);
    println!("  - Latency Penalty:{:.2}", reward.latency_penalty);
    println!("  => TOTAL REWARD:  {:.2}", reward.total_reward);

    // Reset time, measured: the mean over many resets on this machine.
    const RESETS: u32 = 10_000;
    let reset_start = Instant::now();
    for _ in 0..RESETS {
        banking_env.reset();
    }
    let mean_reset = reset_start.elapsed() / RESETS;
    println!("Reset Latency: {mean_reset:?} mean over {RESETS} in-memory resets\n");

    // ── 2. Order Support Environment ─────────────────────────────
    println!("--- Domain 2: Logistics & Order Support ---");
    let mut order_env = OrderSupportTaskEnv::new_default();
    let update_call = ClientToolCall::new(
        "call_addr_update",
        "update_shipping_address",
        serde_json::json!({
            "order_id": "B482",
            "new_address": "789 Pine Road, Springfield"
        }),
    );
    let _ = order_env.execute(&update_call).expect("address update");
    let order_goal = OrderGoal::AddressUpdated {
        order_id: "B482".to_string(),
        expected_address: "789 Pine Road, Springfield".to_string(),
    };
    let order_eval = order_env.verify_goal(&order_goal);
    println!(
        "Order Goal Status: {} - {}\n",
        order_eval.success, order_eval.message
    );

    // ── 3. Clinic Booking Environment ────────────────────────────
    println!("--- Domain 3: Healthcare Appointment Booking ---");
    let mut clinic_env = ClinicBookingTaskEnv::new_default();
    let book_call = ClientToolCall::new(
        "call_book_clinic",
        "book_appointment",
        serde_json::json!({
            "doctor": "Dr. Smith",
            "date": "2026-11-04",
            "time": "10:00",
            "patient_name": "Jordan Lee"
        }),
    );
    let _ = clinic_env.execute(&book_call).expect("appointment booking");
    let clinic_goal = ClinicGoal::AppointmentBooked {
        patient_name: "Jordan Lee".to_string(),
        doctor: "Dr. Smith".to_string(),
        date: "2026-11-04".to_string(),
        time: "10:00".to_string(),
    };
    let clinic_eval = clinic_env.verify_goal(&clinic_goal);
    println!(
        "Clinic Goal Status: {} - {}\n",
        clinic_eval.success, clinic_eval.message
    );

    // ── 4. What this crate does and does not do ──────────────────
    // The environments, verifiers and reward above run in memory with no
    // model and no network. Driving a real voice pipeline against them
    // (text or audio, as fast as the models allow) is `voice-pipes-bench`'s
    // gym runner, which also fires the configured barge-in and measures the
    // agent's latency and overrun. Those figures come from a run, not from
    // this example.
    let messy_speech =
        adversary.make_self_correction("send", "$100 to checking", "$250 to savings");
    println!("--- 4. A scripted repair the bench runner can speak ---");
    println!("Caller: \"{messy_speech}\"");
    println!("Drive it against a worker with the gym suite in voice-pipes-bench.\n");

    println!("=== Quickstart Completed ===");
}
