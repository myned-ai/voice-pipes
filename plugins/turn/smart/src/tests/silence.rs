use super::*;

const MS: usize = 16;

/// A 200 Hz tone at `amplitude` for `ms`.
fn tone(ms: usize, amplitude: f32) -> Vec<f32> {
    (0..ms * MS)
        .map(|i| (i as f32 * 200.0 * std::f32::consts::TAU / 16_000.0).sin() * amplitude)
        .collect()
}

/// Room noise: a quiet tone, 46 dB under the speech.
fn hush(ms: usize) -> Vec<f32> {
    tone(ms, 0.001)
}

fn speech(ms: usize) -> Vec<f32> {
    tone(ms, 0.2)
}

fn kept(samples: &[f32], pause_ms: u64) -> usize {
    len_with_trailing_silence_capped(
        samples,
        Duration::from_millis(pause_ms),
        MAX_TRAILING_SILENCE,
    )
}

#[test]
fn silence_past_the_cap_is_cut_and_the_cap_is_left() {
    let audio = [speech(1_000), hush(600)].concat();
    assert_eq!(kept(&audio, 600), (1_000 + 200) * MS);
    // A longer pause than the window holds silence for cuts no more.
    assert_eq!(kept(&audio, 5_000), (1_000 + 200) * MS);
}

#[test]
fn silence_within_the_cap_is_left_alone() {
    let audio = [speech(1_000), hush(180)].concat();
    assert_eq!(kept(&audio, 180), audio.len());
    assert_eq!(kept(&speech(1_000), 400), 1_000 * MS);
}

/// The engine's pause bounds the cut: quiet audio from before the speaker
/// is said to have stopped is the end of a word, not silence.
#[test]
fn nothing_newer_than_the_reported_pause_is_cut() {
    let audio = [speech(1_000), hush(600)].concat();
    assert_eq!(kept(&audio, 150), audio.len());
    // 300 ms of pause: 100 ms over the cap goes, not the 400 ms the energy
    // alone would take.
    assert_eq!(kept(&audio, 300), audio.len() - 100 * MS);
}

#[test]
fn a_click_in_the_silence_is_not_the_end_of_speech() {
    let audio = [speech(1_000), hush(300), speech(40), hush(260)].concat();
    assert_eq!(kept(&audio, 600), (1_000 + 200) * MS);
}

#[test]
fn a_window_without_speech_is_left_whole() {
    assert_eq!(kept(&hush(2_000), 2_000), 2_000 * MS);
    assert_eq!(kept(&vec![0.0; 2_000 * MS], 2_000), 2_000 * MS);
    assert_eq!(kept(&[], 2_000), 0);
}

/// Speech resumed after a pause: only the silence after the last word
/// counts, not the pause inside the turn.
#[test]
fn a_pause_inside_the_turn_is_kept() {
    let audio = [speech(800), hush(900), speech(700), hush(360)].concat();
    assert_eq!(kept(&audio, 360), audio.len() - 160 * MS);
}
