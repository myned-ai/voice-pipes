//! How much of the window's end is silence, and how much of it the model
//! is shown.
//!
//! Smart Turn was trained on clips that stop almost as the speaker does:
//! on its published test set the median clip has 20 ms of audio after the
//! last word, and fewer than one in ten has 350 ms. The detector is asked
//! during a pause, so its window ends in silence the model seldom saw, and
//! the model reads that silence as the turn being over: measured on that
//! test set, unfinished turns scored as complete rise from 9% with no
//! trailing silence to 13% at 200 ms, 16% at 350 ms and 23% at one second,
//! while finished turns scored as unfinished stop falling after 200 ms.
//! So the window is cut to [`MAX_TRAILING_SILENCE`] before the model runs.

use std::time::Duration;

/// The most silence left after the last speech in the model's window.
pub(crate) const MAX_TRAILING_SILENCE: Duration = Duration::from_millis(200);

/// 20 ms at 16 kHz.
const FRAME: usize = 320;
/// A frame this far under the window's loud frames is not speech.
const BELOW_LOUD_DB: f32 = 30.0;
/// Nor is one under this level, whatever the rest of the window holds.
const FLOOR_DBFS: f32 = -60.0;
/// Fewer loud frames in a row than this is a click, not a word.
const MIN_SPEECH_FRAMES: usize = 3;

/// How many of `samples` (16 kHz mono in `[-1, 1]`) to give the model: all
/// of them, less whatever silence at the end exceeds `max_trailing`.
///
/// `pause` is how long the engine says the speaker has been silent. Nothing
/// more recent than that is cut, however quiet: the end of a word can fall
/// under the energy rule, and the engine's voice activity detector is the
/// better judge of where speech stopped.
pub(crate) fn len_with_trailing_silence_capped(
    samples: &[f32],
    pause: Duration,
    max_trailing: Duration,
) -> usize {
    let silent = trailing_silence(samples).min(samples_in(pause));
    samples.len() - silent.saturating_sub(samples_in(max_trailing))
}

fn samples_in(d: Duration) -> usize {
    usize::try_from(d.as_micros() * 16 / 1000).unwrap_or(usize::MAX)
}

/// Samples after the last speech in `samples`, by frame energy. Zero when
/// no speech is found: a window of room noise has no end of speech to
/// measure from.
fn trailing_silence(samples: &[f32]) -> usize {
    // Newest frame first; a short frame at the old end is left out.
    let levels: Vec<f32> = samples
        .rchunks_exact(FRAME)
        .map(|frame| {
            let power = frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32;
            10.0 * (power + 1e-12).log10()
        })
        .collect();
    let mut sorted = levels.clone();
    sorted.sort_by(f32::total_cmp);
    // The level of the window's loud frames: its 95th percentile.
    let Some(&loud) = sorted.get(sorted.len().saturating_sub(1) * 95 / 100) else {
        return 0;
    };
    let threshold = (loud - BELOW_LOUD_DB).max(FLOOR_DBFS);
    let mut run = 0;
    for (newer, &level) in levels.iter().enumerate() {
        if level > threshold {
            run += 1;
            if run == MIN_SPEECH_FRAMES {
                // `newer` frames lie after this one; the run's other frames
                // are among them.
                return (newer + 1 - MIN_SPEECH_FRAMES) * FRAME;
            }
        } else {
            run = 0;
        }
    }
    0
}

#[cfg(test)]
#[path = "tests/silence.rs"]
mod tests;
