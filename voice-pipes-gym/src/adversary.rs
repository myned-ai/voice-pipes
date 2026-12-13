//! Disfluency adversary: text-level perturbation of a scripted caller
//! utterance for voice-agent stress tests.
//!
//! It works on the words of the utterance, not on audio. It can prefix a
//! hesitation filler ("um, ", "uh, ") and it can turn the first number in
//! the utterance into a spoken self-correction ("240... wait, actually make
//! that 250"), where the intended value is the one said last, so the task's
//! goal is unchanged and the agent has to resolve the repair.
//!
//! Acoustic perturbations (phone codec, noise, clipping, reverb) are not
//! here: `voice-pipes-bench` applies them to recorded audio scenarios. The
//! barge-in fields are read by the bench gym runner, which sends a cancel
//! `barge_in_delay_ms` after the agent's first audio when
//! `attempt_barge_in` is set, and reports how much audio the agent kept
//! sending after it.

use serde::{Deserialize, Serialize};

/// Disfluency and interruption settings for a simulated caller.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AdversaryConfig {
    /// Probability of prefixing a hesitation filler (0.0 to 1.0).
    pub hesitation_rate: f32,
    /// Probability of turning the first number in the utterance into a
    /// spoken self-correction (0.0 to 1.0). Applies only when the text has
    /// a number.
    pub self_correction_rate: f32,
    /// Whether the bench gym runner interrupts the agent mid-response.
    pub attempt_barge_in: bool,
    /// How long after the agent's first audio the runner interrupts (ms).
    pub barge_in_delay_ms: u64,
}

impl Default for AdversaryConfig {
    fn default() -> Self {
        Self {
            hesitation_rate: 0.25,
            self_correction_rate: 0.20,
            attempt_barge_in: false,
            barge_in_delay_ms: 450,
        }
    }
}

/// Transforms clean scenario scripts into disfluent spoken utterances,
/// deterministically from a seed.
#[derive(Debug, Clone)]
pub struct DisfluencyAdversary {
    config: AdversaryConfig,
}

/// The adversary's former name. It never touched audio; the new name says
/// what it does.
#[deprecated(
    since = "0.5.0",
    note = "renamed to `DisfluencyAdversary`: it perturbs text, not audio"
)]
pub type AcousticAdversary = DisfluencyAdversary;

impl Default for DisfluencyAdversary {
    fn default() -> Self {
        Self::new(AdversaryConfig::default())
    }
}

impl DisfluencyAdversary {
    /// Create a new adversary with the given configuration.
    pub fn new(config: AdversaryConfig) -> Self {
        Self { config }
    }

    /// Access the underlying configuration.
    pub fn config(&self) -> &AdversaryConfig {
        &self.config
    }

    /// Apply disfluencies to a prompt: a hesitation filler, a
    /// self-correction of its first number, both or neither, decided by
    /// `seed`. The same seed always gives the same text.
    pub fn perturb_prompt(&self, text: &str, seed: u64) -> String {
        // Deterministic pseudo-random rolls without external random crates:
        // two independent bytes of one LCG step.
        let hash = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let roll_hesitation = ((hash >> 56) % 100) as f32 / 100.0;
        let roll_correction = ((hash >> 40) % 100) as f32 / 100.0;

        let mut out = if roll_correction < self.config.self_correction_rate {
            Self::correct_first_number(text)
        } else {
            text.to_string()
        };
        if roll_hesitation < self.config.hesitation_rate {
            let filler = if hash.is_multiple_of(2) {
                "um, "
            } else {
                "uh, "
            };
            out.insert_str(0, filler);
        }
        out
    }

    /// Construct a self-correction utterance where the caller changes their mind mid-speech.
    pub fn make_self_correction(
        &self,
        prefix: &str,
        initial_value: &str,
        corrected_value: &str,
    ) -> String {
        format!(
            "{prefix} {initial_value}... wait, actually make that {corrected_value}, not {initial_value}"
        )
    }

    /// Replace the first run of digits in `text` with a spoken repair whose
    /// final value is the original number. Text without a number is
    /// returned unchanged.
    fn correct_first_number(text: &str) -> String {
        let Some(start) = text.find(|c: char| c.is_ascii_digit()) else {
            return text.to_string();
        };
        let digits_len = text.get(start..).map_or(0, |rest| {
            rest.chars().take_while(char::is_ascii_digit).count()
        });
        let (Some(head), Some(number), Some(tail)) = (
            text.get(..start),
            text.get(start..start + digits_len),
            text.get(start + digits_len..),
        ) else {
            return text.to_string();
        };
        let Ok(value) = number.parse::<u64>() else {
            return text.to_string();
        };
        let decoy = decoy_for(value);
        format!("{head}{decoy}... wait, actually make that {number}{tail}")
    }
}

/// A plausible wrong first attempt at `value`: the previous round ten for
/// numbers from twenty up, the next integer below that. Never `value`.
fn decoy_for(value: u64) -> u64 {
    if value >= 20 {
        (value / 10) * 10 - 10
    } else {
        value + 1
    }
}

#[cfg(test)]
#[path = "tests/adversary.rs"]
mod tests;
