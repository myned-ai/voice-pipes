//! Protocol-agnostic audio codec plugin trait and registry.
//!
//! Implement [`AudioEncoder`], [`AudioDecoder`], and [`AudioCodecFactory`] in
//! an isolated plugin crate (for example `voice-pipes-codec-opus`) that depends
//! only on `voice-pipes-sdk`, and register it at startup via
//! [`register_codec_factory`].
//!
//! Keeping codecs behind this trait keeps the core `voice-pipes` engine free of
//! codec dependencies while allowing WebSocket, WebTransport, and WebRTC edge
//! gateways to share the exact same codec plugins.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};

use parking_lot::RwLock;

/// Canonical registry name for the Opus wire audio codec.
pub const CODEC_OPUS: &str = "opus";

/// Errors produced by an [`AudioEncoder`], [`AudioDecoder`], or
/// [`AudioCodecFactory`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CodecError {
    /// The requested sample rate is not supported by this codec.
    #[error("unsupported sample rate {0} Hz")]
    UnsupportedSampleRate(u32),
    /// Invalid codec configuration (e.g. unsupported channel count or frame size).
    #[error("invalid codec configuration: {0}")]
    InvalidConfig(String),
    /// Encoding failed.
    #[error("audio encode error: {0}")]
    Encode(String),
    /// Decoding failed.
    #[error("audio decode error: {0}")]
    Decode(String),
}

/// Configuration used to instantiate an [`AudioEncoder`] or [`AudioDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioCodecConfig {
    /// Audio sample rate in Hz (e.g. `16_000`, `24_000`, `48_000`).
    pub sample_rate: u32,
    /// Number of channels (`1` = mono, `2` = stereo).
    pub channels: u16,
    /// Target encoder bitrate in bits per second (default: `24_000`).
    pub bitrate_bps: u32,
    /// Target frame duration in milliseconds (default: `20`).
    pub frame_duration_ms: u16,
    /// Enable Discontinuous Transmission (DTX) during silence (default: `true`).
    pub dtx: bool,
    /// Enable in-band Forward Error Correction (FEC) for lossy transports (default: `false`).
    pub inband_fec: bool,
}

impl AudioCodecConfig {
    /// Create a default mono voice codec configuration for `sample_rate` Hz
    /// (`24 kbps`, `20 ms` frames, `DTX` enabled).
    pub const fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            channels: 1,
            bitrate_bps: 24_000,
            frame_duration_ms: 20,
            dtx: true,
            inband_fec: false,
        }
    }

    with_setters!(
        with_channels => channels: u16,
        with_bitrate_bps => bitrate_bps: u32,
        with_frame_duration_ms => frame_duration_ms: u16,
        with_dtx => dtx: bool,
        with_inband_fec => inband_fec: bool,
    );
}

/// Stateful per-session audio encoder (PCM `i16` → compressed wire packets).
///
/// Implementations buffer arbitrary-length input PCM chunks internally and emit
/// zero or more complete codec frames (e.g. 20 ms Opus packets).
pub trait AudioEncoder: Send {
    /// Feed `pcm` samples and return all newly completed encoded packets.
    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, CodecError>;

    /// Zero-pad and emit any remaining buffered samples (e.g. at end-of-utterance).
    fn flush(&mut self) -> Result<Vec<Vec<u8>>, CodecError>;

    /// Discard any buffered PCM and reset encoder state (e.g. on `ClearAudio` barge-in).
    fn reset(&mut self);

    /// Dynamically update the target bitrate in bits per second (for adaptive quality).
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), CodecError>;

    /// Sample rate in Hz that this encoder expects.
    fn sample_rate(&self) -> u32;
}

/// Stateful per-session audio decoder (compressed wire packets → PCM `i16`).
pub trait AudioDecoder: Send {
    /// Decode one compressed packet into mono/interleaved `i16` PCM samples.
    fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, CodecError>;

    /// Synthesize `frame_samples` of Packet Loss Concealment (PLC) audio when a
    /// packet is lost on an unreliable transport.
    fn conceal(&mut self, frame_samples: usize) -> Result<Vec<i16>, CodecError>;

    /// Reset internal decoder state.
    fn reset(&mut self);

    /// Sample rate in Hz that this decoder outputs.
    fn sample_rate(&self) -> u32;
}

/// Factory that constructs per-session [`AudioEncoder`] and [`AudioDecoder`]
/// instances for a named codec (e.g. `"opus"`).
pub trait AudioCodecFactory: Send + Sync + fmt::Debug {
    /// Canonical lowercase codec name (e.g. `"opus"`).
    fn name(&self) -> &str;

    /// Construct a stateful encoder for one session.
    fn create_encoder(
        &self,
        config: &AudioCodecConfig,
    ) -> Result<Box<dyn AudioEncoder>, CodecError>;

    /// Construct a stateful decoder for one session.
    fn create_decoder(
        &self,
        config: &AudioCodecConfig,
    ) -> Result<Box<dyn AudioDecoder>, CodecError>;
}

// ── Global registry ─────────────────────────────────────────

fn codec_registry() -> &'static RwLock<HashMap<String, Arc<dyn AudioCodecFactory>>> {
    static REGISTRY: OnceLock<RwLock<HashMap<String, Arc<dyn AudioCodecFactory>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Register an [`AudioCodecFactory`] under its canonical lowercase [`name`](AudioCodecFactory::name).
///
/// Returns `Err(existing_name)` if a factory is already registered under that name.
pub fn register_codec_factory(factory: Arc<dyn AudioCodecFactory>) -> Result<(), String> {
    let key = factory.name().to_ascii_lowercase();
    let mut map = codec_registry().write();
    if map.contains_key(&key) {
        return Err(key);
    }
    map.insert(key, factory);
    Ok(())
}

/// Look up a registered [`AudioCodecFactory`] by name (case-insensitive).
pub fn get_codec_factory(name: &str) -> Option<Arc<dyn AudioCodecFactory>> {
    let key = name.to_ascii_lowercase();
    codec_registry().read().get(&key).map(Arc::clone)
}

/// List all currently registered audio codec names, sorted alphabetically.
pub fn registered_codecs() -> Vec<String> {
    let mut names: Vec<String> = codec_registry().read().keys().cloned().collect();
    names.sort();
    names
}
