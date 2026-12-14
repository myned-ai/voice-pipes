//! Caller clips built into the crate, so an interruption scenario runs on any
//! machine and in the container without audio files next to it.
//!
//! A scenario names one as `builtin:<name>` where it would give a WAV path.
//! The speech was synthesised with Kokoro-82M (voice `af_heart`); `knock` is a
//! generated noise burst. All are 16 kHz mono 16-bit PCM.

/// Prefix of a clip path that names a built-in clip.
pub const BUILTIN_PREFIX: &str = "builtin:";

const CLIPS: &[(&str, &[u8])] = &[
    (
        "capital-of-france",
        include_bytes!("../assets/interruptions/capital-of-france.wav"),
    ),
    (
        "days-instead",
        include_bytes!("../assets/interruptions/days-instead.wav"),
    ),
    ("go-on", include_bytes!("../assets/interruptions/go-on.wav")),
    ("knock", include_bytes!("../assets/interruptions/knock.wav")),
    (
        "mm-hmm",
        include_bytes!("../assets/interruptions/mm-hmm.wav"),
    ),
    (
        "repeat-that",
        include_bytes!("../assets/interruptions/repeat-that.wav"),
    ),
    ("stop", include_bytes!("../assets/interruptions/stop.wav")),
];

/// The WAV file of a built-in clip.
pub fn builtin(name: &str) -> anyhow::Result<&'static [u8]> {
    CLIPS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, wav)| *wav)
        .ok_or_else(|| {
            let known: Vec<&str> = CLIPS.iter().map(|(n, _)| *n).collect();
            anyhow::anyhow!("no built-in clip {name:?}; there are: {}", known.join(", "))
        })
}
