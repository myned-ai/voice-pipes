# Voice Pipes Gym — Architecture

**Status:** active
**Last verified:** 2026-12-12
**Owner:** Docs

## 1. What it is

**Voice Pipes Gym** is a pure-Rust crate (`voice-pipes-gym`) of in-memory task environments and a reward evaluator, plus a runner in `voice-pipes-bench` that drives those environments against a live pipeline worker. It exists so a voice agent is scored on the state it produced (a transfer made, an address changed, a slot booked) rather than on its reply text, and so a pipeline change can be regression-tested on outcomes and latency.

It is deliberately small:

- **In-memory state**: three task state machines, no database, no container, no Python dependency.
- **Deterministic text perturbation**: a disfluency adversary that adds hesitation fillers and spoken self-corrections to the caller's text, from a seed.
- **A composite reward** of verified outcome, measured latency and measured barge-in overrun, with optional slot and etiquette terms for callers that measure them.
- **Built on the SDK**: environments speak `ClientToolSpec` and `ClientToolCall`, the same schemas any Voice Pipes client uses to advertise tools, so an external tool server could be adapted to the `TaskEnvironment` trait without touching the engine.

This document also says what the gym is **not**, because earlier drafts described more than was built. There is no Python or Gymnasium binding, no training loop, no virtual clock in the gym runner, and the adversary does not produce audio.

---

## 2. Layers

```
┌────────────────────────────────────────────────────────────────────────┐
│                    Your trainer or CI job (not in this repo)           │
│   samples candidates, calls the bench API or the crate, updates policy │
└───────────────────────────────────┬────────────────────────────────────┘
                                    │
┌───────────────────────────────────▼────────────────────────────────────┐
│                 voice-pipes-bench: gym runner                           │
│   • WebSocket client that advertises the environment's tools           │
│   • Sends perturbed caller text, answers tool calls from the env       │
│   • Optional barge-in probe: cancel after a delay, count audio overrun  │
│   • Builds GymResult: evaluation + reward + tool-call count            │
└───────────────────────────────────┬────────────────────────────────────┘
                                    │
┌───────────────────────────────────▼────────────────────────────────────┐
│                 voice-pipes-gym: trait TaskEnvironment                 │
│   Banking, Order Support, Clinic Booking (in-memory, reset())          │
│   DisfluencyAdversary (text), GymRewardBreakdown                        │
└───────────────────────────────────┬────────────────────────────────────┘
                                    │
┌───────────────────────────────────▼────────────────────────────────────┐
│                    Voice Pipes worker under test                        │
│         LLM + TTS (+ STT / VAD, which gym text turns do not exercise)   │
└────────────────────────────────────────────────────────────────────────┘
```

### Crates involved
1. **`voice-pipes-gym`**: the `TaskEnvironment` trait, the three environments, `DisfluencyAdversary`, `GymRewardWeights` and `GymRewardBreakdown`. `#![forbid(unsafe_code)]`, no network.
2. **`voice-pipes-bench`**: the gym runner (`runner/gym.rs`), `GymTaskConfig` (domain, goal, scripted prompts, adversary config, reward weights) and `GymResult`.

Nothing else. In particular there is no `voice-pipes-gym-ffi` crate and no MCP bridge; both were proposals that did not ship.

---

## 3. Task Environments

All environments implement `voice_pipes_sdk::agent::ClientToolSpec` / `ClientToolCall`.

### Banking (`BankingTaskEnv`)
- **Tools**: `get_balance(account)`, `transfer_funds(from_account, to_account, amount)`, `lock_card(card_last4)`.
- **Goals**: `BankingGoal::Transfer { from_account, to_account, expected_amount }`, card lock.
- **Verification**: balances match the expected delta; a transfer that would overdraw fails with `insufficient_funds`.

### Order Support (`OrderSupportTaskEnv`)
- **Tools**: `lookup_order(order_id)`, `update_shipping_address(order_id, new_address)`, `cancel_order(order_id, reason)`.
- **Verification**: the target order carries the new address text exactly; a shipped order refuses an address change.

### Clinic Booking (`ClinicBookingTaskEnv`)
- **Tools**: `find_slots(doctor, date)`, `book_appointment(doctor, date, time, patient_name)`.
- **Verification**: exactly one appointment matches doctor, date and time; a taken slot cannot be booked twice.

The scripted prompts for each goal come from `GymTaskConfig.prompts` in the bench suite; the adversary perturbs them before they are sent.

---

## 4. Composite Reward

$$\mathcal{R} = R_{\text{task}} + R_{\text{slot}} + R_{\text{turn}} - P_{\text{latency}} - P_{\text{barge\_in}}$$

1. **$R_{\text{task}}$**: `TaskEvaluation.score` (0 or 1) times `task_success_weight` (default 1.0).
2. **$R_{\text{slot}}$**: slot accuracy in $[0,1]$ times `slot_accuracy_weight` (0.5), **only when the caller measured it**. The bench runner does not, and passes `None`.
3. **$R_{\text{turn}}$**: etiquette in $[-1,1]$ times `turn_etiquette_weight` (0.2), **only when measured**. The bench runner does not, and passes `None`.
4. **$P_{\text{latency}}$**: $\max(0, \text{latency} - 500\text{ ms}) \times 0.002$ on the average turn latency the runner observed (prompt sent to turn completed).
5. **$P_{\text{barge\_in}}$**: $\max(0, \text{overrun} - 200\text{ ms}) \times 0.005$ on the largest overrun the barge-in probe measured. `None` when no barge-in was attempted or none took effect.

An unmeasured term is `None` and contributes nothing; the evaluator never substitutes a placeholder score for something nobody observed. This is the same rule the engine applies to metrics: missing is `null`, never `0`.

---

## 5. What the runner measures, and what it does not

The gym runner's caller is **text**. Each scripted turn is sent as a `text` control message after the adversary has perturbed it. The worker then runs its LLM and streams TTS audio back, so:

- **Measured**: turn latency (text sent to `turn_completed`), tool calls and their arguments, the final environment state, and when `attempt_barge_in` is set, the audio the agent kept sending after a cancel until the pipeline confirmed the interruption (`clear_audio`, `text_truncated`, or `turn_completed` with `interrupted`), in ms at 32 bytes per ms of 16 kHz mono PCM.
- **Not exercised**: STT, VAD and turn detection. A gym scenario tells you nothing about the recogniser's handling of hesitations, because no audio of a hesitation is produced. The bench's recorded-audio and barge-in scenarios (which can replay faster than real time with `inject_speed = 0.0`) are the tools for that.
- **Not measured**: slot extraction accuracy and turn etiquette. Both are `None` in the reward.

The reset of an environment is a struct re-initialisation and takes microseconds; the quickstart example measures and prints it rather than this document quoting a figure. Throughput of a gym run is bounded by the worker's LLM and TTS, not by the gym.

---

## 6. Using it for training

The crate supplies deterministic prompts, verifiable outcomes and a scalar reward. It does not supply a training loop, a sampler, or model bindings, and nothing in this repository calls TRL, vLLM or any trainer. A GRPO or DPO job that uses the gym would be written outside the repository and would:

1. Sample $K$ candidate responses for a perturbed prompt.
2. Apply each to a fresh environment (directly in Rust, or through the bench runner for real pipeline latency) and compute the reward.
3. Normalise within the group, $A_i = (\mathcal{R}_i - \mu)/(\sigma + \epsilon)$, and update the policy.

[`scripts/gym_grpo_reward_demo.py`](../../scripts/gym_grpo_reward_demo.py) demonstrates steps 2 and 3 on four hardcoded candidates with the crate's default weights. It performs no training and contacts no model.

Hardware and throughput claims for such a job depend on the models you pick and are not something this crate can promise.

---

## 7. Regression use

Before a prompt, tool or model change:

```sh
cargo test -p voice-pipes-gym
cargo test -p voice-pipes-bench --test gym_task
```

and, against a running worker, post `voice-pipes-bench/examples/benchmark/gym-suite.json` to the orchestrator's benchmark API (see the [guide](../guides/voice-pipes-gym.md)). Compare pass rate, turn latency and barge-in overrun with the previous run.

---

## 8. Invariants

- `#![forbid(unsafe_code)]`; compiles under `-D warnings`; non-test code denies indexing slicing and panicking unwraps.
- Unmeasured reward terms are `None`, never `0`; a barge-in the pipeline never confirmed yields no overrun figure.
- The adversary is deterministic for a given `(text, seed)`; the same seed produces the same utterance on every platform.
- Environments reset to their exact initial state; `reset()` is in-memory and allocates nothing beyond the initial state.
