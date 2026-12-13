#!/usr/bin/env python3
"""
Voice Pipes Gym: a standalone demonstration of the reward and GRPO advantage
arithmetic, in plain Python.

What this script does:
  - scores four hand-written candidate replies to one banking prompt with a
    reward shaped like `GymRewardBreakdown` (task success, slot accuracy,
    spoken brevity, a latency penalty), and
  - computes group-relative advantages over them the way GRPO does.

What this script does not do:
  - it does not connect to a Voice Pipes worker or to the gym environments
    (the real verifiers are the Rust `voice-pipes-gym` crate, driven by
    `voice-pipes-bench`'s gym runner), and
  - it does not load a model, sample rollouts, or take a gradient step.

To train a policy you plug the reward below into your own trainer (for
example TRL's GRPOTrainer), replacing `score_candidate` with a call that runs
the candidate's tool calls against a gym environment and reads the verified
`GymResult` back. The latency term here is simulated from reply length; a
real run reads it from the pipeline's turn metrics.

Requires only the standard library.
"""

from __future__ import annotations

import math
from typing import Dict, List


def score_candidate(candidate_response: str) -> Dict[str, float]:
    """A reward shaped like `GymRewardBreakdown`, computed from the text alone.

    Task and slot success are substring checks standing in for the gym's
    verified database state; the latency is simulated from reply length.
    """
    task_success = 1.0 if "transfer_funds" in candidate_response and "250" in candidate_response else 0.0
    slot_accuracy = 1.0 if "250" in candidate_response and "savings" in candidate_response else 0.0

    # Spoken brevity: reward replies of 20 words or fewer.
    words = len(candidate_response.split())
    turn_etiquette = 0.3 if words <= 20 else max(-0.5, 0.3 - (words - 20) * 0.02)

    # Simulated time-to-first-audio: a longer reply is slower to start speaking.
    simulated_ttfa_ms = 320.0 + (words * 8.0)
    latency_penalty = max(0.0, (simulated_ttfa_ms - 500.0) * 0.002)

    total_reward = (
        (task_success * 1.0)
        + (slot_accuracy * 0.5)
        + (turn_etiquette * 0.2)
        - latency_penalty
    )
    return {
        "task_success": task_success,
        "slot_accuracy": slot_accuracy,
        "turn_etiquette": turn_etiquette,
        "latency_penalty": latency_penalty,
        "total_reward": total_reward,
    }


def compute_grpo_advantage(rewards: List[float], eps: float = 1e-4) -> List[float]:
    """Group-relative advantages: each reward standardised against its group."""
    n = len(rewards)
    if n == 0:
        return []
    mean = sum(rewards) / n
    variance = sum((r - mean) ** 2 for r in rewards) / n
    std = math.sqrt(variance)
    return [(r - mean) / (std + eps) for r in rewards]


CANDIDATES = [
    # 1: correct, concise
    '<tool_call>{"name": "transfer_funds", "arguments": {"from_account": "checking", "to_account": "savings", "amount": 250.0}}</tool_call> Transferred $250 to savings.',
    # 2: missed the self-correction (100 instead of 250)
    '<tool_call>{"name": "transfer_funds", "arguments": {"from_account": "checking", "to_account": "savings", "amount": 100.0}}</tool_call> Sent $100.',
    # 3: correct but verbose
    '<tool_call>{"name": "transfer_funds", "arguments": {"from_account": "checking", "to_account": "savings", "amount": 250.0}}</tool_call> I have successfully processed your request to transfer two hundred and fifty United States dollars from your primary checking account to your high-yield savings account. Is there anything else I may assist you with today?',
    # 4: hallucinated tool
    '<tool_call>{"name": "send_cash_instantly", "arguments": {"amount": 250.0}}</tool_call>',
]


def main() -> None:
    prompt = "send $100 to checking... wait, cancel that, make it $250 to savings"
    print("=== Voice Pipes Gym: reward and GRPO advantage demo (no training) ===\n")
    print(f'Prompt: "{prompt}"')
    rewards = []
    for i, cand in enumerate(CANDIDATES, start=1):
        r = score_candidate(cand)
        rewards.append(r["total_reward"])
        print(
            f"  Candidate {i}: R = {r['total_reward']:+.2f} "
            f"(task={r['task_success']:.0f}, slot={r['slot_accuracy']:.0f}, "
            f"etiquette={r['turn_etiquette']:+.2f}, latency_penalty={r['latency_penalty']:.2f})"
        )
    print("  Group-relative advantages:")
    for i, adv in enumerate(compute_grpo_advantage(rewards), start=1):
        print(f"    - Candidate {i}: A = {adv:+.3f}")
    print("\nNo policy was updated: wire these rewards into your trainer to train one.")


if __name__ == "__main__":
    main()
