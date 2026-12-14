# Voice Pipes Gym

**Status:** active  
**Last verified:** 2026-12-12  
**Owner:** Core / Bench  

**Voice Pipes Gym** (`voice-pipes-gym`) is a small, pure-Rust crate of in-memory task environments, a text-level disfluency adversary and a composite reward evaluator for testing voice agents. `voice-pipes-bench` drives these environments against a running pipeline worker, so an agent is scored on what it actually did to the environment's state, not on what its reply text claimed.

What is in the crate, and only that:

- **Three in-memory task environments** (banking, order support, clinic booking). Each exposes client tools, executes tool calls against its own state, verifies a goal against that state, and resets to its initial state in memory. Resets are a struct re-initialisation; the quickstart measures the time on your machine instead of quoting one.
- **A disfluency adversary** that perturbs the caller's *text*: a hesitation filler prefix and a spoken self-correction of the first number. It does not render audio and does not model noise or packet loss. Acoustic perturbations live in `voice-pipes-bench`'s recorded-audio scenarios.
- **A composite reward** that adds task success and, when a runner measured them, slot accuracy and turn etiquette, and subtracts penalties for latency over budget and for audio sent after a barge-in. Terms a runner did not measure are `None` and add nothing.
- **A barge-in probe in the bench gym runner**: when the adversary config asks for it, the runner sends a cancel a fixed delay after the agent's first audio and counts the audio the agent still sent until the pipeline confirmed the interruption.

What is **not** in the repository: a training loop, Python bindings, a Gymnasium adapter, or any TRL / vLLM integration. The Python script shipped next to the crate ([`scripts/gym_grpo_reward_demo.py`](../../scripts/gym_grpo_reward_demo.py)) demonstrates the reward arithmetic and GRPO advantage normalisation on four hardcoded candidates; it trains nothing. See [Using the gym from a trainer](#using-the-gym-from-a-trainer) for what you would have to write.

---

## 5-Minute Quickstart

### 1. Run the Standalone Rust Example

```sh
cargo run -p voice-pipes-gym --example quickstart
```

The example:
1. Instantiates a `BankingTaskEnv` with sample accounts.
2. Perturbs a caller prompt with `DisfluencyAdversary` (hesitation and self-correction).
3. Executes a simulated agent tool call (`transfer_funds`).
4. Verifies the account state against `BankingGoal::Transfer`.
5. Computes the reward breakdown with the unmeasured terms left out.
6. Measures the mean reset time over 10,000 resets and prints it.

Everything it prints is measured or computed in the process; nothing is a quoted figure.

### 2. Quickstart Code Snippet

```rust
use voice_pipes_gym::{
    AdversaryConfig, BankingGoal, BankingTaskEnv, ClientToolCall, DisfluencyAdversary,
    GymRewardBreakdown, GymRewardWeights, TaskEnvironment,
};

// 1. Initialise the environment with its default state
let mut env = BankingTaskEnv::new_default();

// 2. Perturb the caller's text, deterministically from a seed
let adversary = DisfluencyAdversary::new(AdversaryConfig {
    hesitation_rate: 1.0,
    self_correction_rate: 1.0,
    ..AdversaryConfig::default()
});
let spoken = adversary.perturb_prompt("Transfer 250 dollars from checking to savings", 42);
// e.g. "um, transfer 240... wait, actually make that 250 dollars from checking to savings"

// 3. The agent under test executes a tool call
let call = ClientToolCall::new(
    "call-1",
    "transfer_funds",
    serde_json::json!({
        "from_account": "checking",
        "to_account": "savings",
        "amount": 250.0
    }),
);
let _result = env.execute(&call).expect("tool execution succeeds");

// 4. Verify the ground truth
let goal = BankingGoal::Transfer {
    from_account: "checking".to_string(),
    to_account: "savings".to_string(),
    expected_amount: 250.0,
};
let eval = env.verify_goal(&goal);
assert!(eval.success);

// 5. Reward: only the terms this caller measured
let weights = GymRewardWeights::default();
let reward = GymRewardBreakdown::compute(
    &weights,
    &eval,
    None,        // slot accuracy: not measured here
    None,        // turn etiquette: not measured here
    Some(380.0), // observed turn latency in ms (under the 500 ms budget)
    None,        // no barge-in attempted
);
println!("Composite Reward: {:.2}", reward.total_reward);

// 6. Back to the initial state
env.reset();
```

---

## The Three Task Environments

Each environment implements the [`TaskEnvironment`](../../voice-pipes-gym/src/env.rs) trait: `tools()` returns the client tool specs to advertise, `execute()` applies a tool call to the in-memory state, `verify_goal()` compares the state with a goal and `reset()` restores the initial state.

| Domain | Module | Tools | Goal verification |
|---|---|---|---|
| **Banking** | `voice_pipes_gym::banking` | `get_balance`, `transfer_funds`, `lock_card` | Balance arithmetic, card state |
| **Order Support** | `voice_pipes_gym::orders` | `lookup_order`, `update_shipping_address`, `cancel_order` | Address text and order status |
| **Clinic Booking** | `voice_pipes_gym::clinic` | `find_slots`, `book_appointment` | Exact doctor / date / time reservation, no double booking |

### 1. Banking (`BankingTaskEnv`)
- **Default accounts**: `checking` ($1,250.00), `savings` ($5,400.00), `credit` (-$320.00).
- **Cards**: one active card ending in `4829`.
- **Invariant**: a transfer that would take `checking` negative fails with `insufficient_funds`.

### 2. Order Support (`OrderSupportTaskEnv`)
- **Default orders**: `B482` (status `processing`), `K901` (status `shipped`).
- **Invariant**: an address change on `K901` is rejected because the order has shipped.

### 3. Clinic Appointments (`ClinicBookingTaskEnv`)
- **Schedules**: `Dr. Smith` (`10:00`, `14:00`) and `Dr. Taylor` (`09:00`, `11:30`, `15:00`) on `2026-11-04`.
- **Invariant**: a booked slot is removed; booking it again is rejected.

---

## Disfluency Adversary

Callers hesitate and change their minds mid-sentence. [`DisfluencyAdversary`](../../voice-pipes-gym/src/adversary.rs) applies two text perturbations, each rolled independently from the seed so a given `(text, seed)` always produces the same utterance:

```rust
let adversary = DisfluencyAdversary::new(AdversaryConfig {
    hesitation_rate: 0.3,       // probability of a leading "um, " or "uh, "
    self_correction_rate: 0.2,  // probability of a spoken repair of the first number
    attempt_barge_in: true,     // the bench gym runner interrupts the agent mid-response
    barge_in_delay_ms: 450,     // ... this long after the agent's first audio
});
```

- **Hesitation**: prefixes `"um, "` or `"uh, "`.
- **Self-correction**: the first run of digits becomes `"<decoy>... wait, actually make that <value>"`. The value the caller says last is the intended one, so the task goal is unchanged and the agent has to resolve the repair. Text without a number is left alone.
- **Barge-in**: the two fields are read by the bench gym runner (below), not by the adversary itself.

`AcousticAdversary` is a deprecated alias for the same type. It never touched audio; the new name says what it does.

---

## Composite Reward

$$\mathcal{R} = R_{\text{task}} + R_{\text{slot}} + R_{\text{turn}} - P_{\text{latency}} - P_{\text{barge\_in}}$$

| Term | Source | Default weight |
|---|---|---|
| $R_{\text{task}}$ | `TaskEvaluation.score` from `verify_goal()` (0 or 1) | `1.0` |
| $R_{\text{slot}}$ | slot accuracy in $[0, 1]$, **if the caller measured it**, else absent | `0.5` |
| $R_{\text{turn}}$ | turn etiquette in $[-1, 1]$, **if the caller measured it**, else absent | `0.2` |
| $P_{\text{latency}}$ | $\max(0, \text{latency} - 500\text{ ms}) \times 0.002$ | budget `500 ms`, factor `0.002` |
| $P_{\text{barge\_in}}$ | $\max(0, \text{overrun} - 200\text{ ms}) \times 0.005$ | factor `0.005` |

`GymRewardBreakdown::compute` takes `slot_accuracy` and `turn_etiquette` as `Option`. The bench gym runner extracts no slots and scores no cadence, so it passes `None` for both, and a gym scenario's reward is the verified outcome, the measured turn latency and the measured barge-in overrun. Nothing in the repository today fills in the slot or etiquette terms; they exist for a caller that measures them.

---

## Running the Gym Against a Pipeline

The bench gym runner connects to a worker over WebSocket, advertises the environment's tools in the handshake, sends each scripted turn as text (after the adversary has perturbed it), answers the agent's tool calls from the environment, and verifies the goal when the conversation ends.

```
[ scripted caller text ] ─► DisfluencyAdversary ─► worker (LLM + TTS) ─► tool calls ─► TaskEnvironment ─► verify_goal
                                                        │
                                   attempt_barge_in: cancel after barge_in_delay_ms,
                                   count agent audio until clear_audio / text_truncated
```

The caller side is text. The worker still runs its LLM and TTS, so the turn latency and the barge-in overrun are real measurements of the pipeline under test, but STT and VAD are not exercised by a gym scenario. To stress the recogniser and the turn detector, use the bench's recorded-audio and barge-in scenarios, which can be replayed faster than real time (`inject_speed = 0.0`).

### Barge-in measurement

With `attempt_barge_in = true`, the runner arms a timer on the first binary audio frame of a turn, sends `{"type":"control","payload":{"action":"cancel"}}` when `barge_in_delay_ms` elapses, and from then on sums the bytes of audio frames it receives until the pipeline confirms the interruption (`clear_audio`, `text_truncated`, or `turn_completed` with `interrupted`). The sum divided by 32 (16 kHz mono 16-bit PCM) is the overrun in milliseconds; the largest overrun over the session's turns feeds $P_{\text{barge\_in}}$. If the pipeline never confirms the interruption, the overrun is `None`, not `0`.

### 1. Launch a Local Pipeline Worker

```sh
voice-pipes --config examples/bench/bench-gym.toml serve
```

### 2. Execute the Gym Benchmark Suite

The suite [`voice-pipes-bench/examples/benchmark/gym-suite.json`](../../voice-pipes-bench/examples/benchmark/gym-suite.json) covers the three domains. Post it to the orchestrator and trigger it:

```sh
curl -X POST http://127.0.0.1:8800/api/v1/benchmark/experiments \
  -H "Content-Type: application/json" \
  -d @voice-pipes-bench/examples/benchmark/gym-suite.json

curl -X POST http://127.0.0.1:8800/api/v1/benchmark/experiments/suite-gym-native/run
```

Each scenario result carries a `GymResult` with the domain, the `TaskEvaluation`, the reward breakdown and the number of tool calls executed, alongside the scenario's usual latency metrics.

### 3. Offline checks

```sh
cargo test -p voice-pipes-gym
cargo test -p voice-pipes-bench --test gym_task
```

---

## Using the gym from a trainer

The crate gives a trainer the three things it needs from an environment: a deterministic prompt perturbation, verifiable outcomes and a scalar reward. It does not give it a training loop. To use it for GRPO or DPO you would write, outside this repository:

1. A sampler that produces $K$ candidate responses (tool calls plus reply text) for one perturbed prompt.
2. A harness that applies each candidate to a fresh `TaskEnvironment` (or drives it through the bench gym runner for real latency) and calls `GymRewardBreakdown::compute`.
3. Group-relative advantage normalisation, $A_i = (\mathcal{R}_i - \mu) / (\sigma + \epsilon)$, and the policy update in your trainer of choice.

[`scripts/gym_grpo_reward_demo.py`](../../scripts/gym_grpo_reward_demo.py) shows steps 2 and 3 on four hardcoded candidates with the same weights as the Rust crate:

```sh
python scripts/gym_grpo_reward_demo.py
```

There are no Python bindings for the environments today. A trainer in Python either reimplements the three small state machines or drives the Rust bench runner over its HTTP API.
