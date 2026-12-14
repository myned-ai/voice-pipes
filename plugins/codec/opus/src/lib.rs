//! Isolated reference `libopus` audio codec plugin for Voice Pipes.
//!
//! Depends **only** on `voice-pipes-sdk` and `opus2` (statically bundled Xiph
//! `libopus`, BSD-3-Clause).
//!
//! Registers under the canonical name `"opus"` and encodes/decodes natively at
//! `8 / 12 / 16 / 24 / 48 kHz` without extra server-side resampling, using
//! `libopus`'s native `OPUS_APPLICATION_VOIP` + `OPUS_SIGNAL_VOICE` + VBR
//! tuning for artifact-free real-time speech.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::cast_possible_truncation
    )
)]

use std::sync::Arc;

use opus2::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use voice_pipes_sdk::codec::{
    AudioCodecConfig, AudioCodecFactory, AudioDecoder, AudioEncoder, CodecError,
};

/// Maximum single Opus packet payload size (RFC 6716 recommends >= 1275 bytes;
/// 4000 bytes comfortably covers fullband stereo / DRED frames).
const MAX_OPUS_PACKET_BYTES: usize = 4000;

/// Maximum decoded samples per channel in a single Opus packet (120 ms @ 48 kHz).
const MAX_DECODED_SAMPLES_PER_CHANNEL: usize = 5760;

/// Opus-supported sampling rates (Hz).
const SUPPORTED_SAMPLE_RATES: &[u32] = &[8_000, 12_000, 16_000, 24_000, 48_000];

/// Default encoder complexity (0..=10). 5 balances speech quality and low CPU
/// for high-density concurrent voice sessions.
const DEFAULT_COMPLEXITY: i32 = 5;

fn validate_config(config: &AudioCodecConfig) -> Result<(Channels, usize, usize), CodecError> {
    if !SUPPORTED_SAMPLE_RATES.contains(&config.sample_rate) {
        return Err(CodecError::UnsupportedSampleRate(config.sample_rate));
    }
    let (channels, ch_count) = match config.channels {
        1 => (Channels::Mono, 1usize),
        2 => (Channels::Stereo, 2usize),
        other => {
            return Err(CodecError::InvalidConfig(format!(
                "opus supports 1 or 2 channels, got {other}"
            )));
        }
    };
    if !matches!(config.frame_duration_ms, 10 | 20 | 40 | 60) {
        return Err(CodecError::InvalidConfig(format!(
            "unsupported opus frame_duration_ms {}; expected 10, 20, 40, or 60",
            config.frame_duration_ms
        )));
    }
    let frame_samples =
        (config.sample_rate / 1000) as usize * usize::from(config.frame_duration_ms) * ch_count;
    Ok((channels, ch_count, frame_samples))
}

struct OpusAudioEncoder {
    encoder: Encoder,
    sample_rate: u32,
    frame_samples: usize,
    pending: Vec<i16>,
}

impl OpusAudioEncoder {
    fn new(config: &AudioCodecConfig) -> Result<Self, CodecError> {
        let (channels, _, frame_samples) = validate_config(config)?;
        let mut encoder = Encoder::new(config.sample_rate, channels, Application::Voip)
            .map_err(|e| CodecError::InvalidConfig(format!("libopus encoder init: {e}")))?;

        encoder
            .set_signal(Signal::Voice)
            .map_err(|e| CodecError::InvalidConfig(format!("libopus set_signal: {e}")))?;
        encoder
            .set_vbr(true)
            .map_err(|e| CodecError::InvalidConfig(format!("libopus set_vbr: {e}")))?;
        encoder
            .set_complexity(DEFAULT_COMPLEXITY)
            .map_err(|e| CodecError::InvalidConfig(format!("libopus set_complexity: {e}")))?;
        encoder
            .set_dtx(config.dtx)
            .map_err(|e| CodecError::InvalidConfig(format!("libopus set_dtx: {e}")))?;
        encoder
            .set_inband_fec(config.inband_fec)
            .map_err(|e| CodecError::InvalidConfig(format!("libopus set_inband_fec: {e}")))?;

        if config.bitrate_bps > 0 {
            let bps = i32::try_from(config.bitrate_bps)
                .unwrap_or(510_000)
                .clamp(6_000, 510_000);
            encoder
                .set_bitrate(Bitrate::Bits(bps))
                .map_err(|e| CodecError::InvalidConfig(format!("libopus set_bitrate: {e}")))?;
        }

        Ok(Self {
            encoder,
            sample_rate: config.sample_rate,
            frame_samples,
            pending: Vec::with_capacity(frame_samples * 2),
        })
    }

    fn encode_exact_frame(&mut self, frame: &[i16]) -> Result<Vec<u8>, CodecError> {
        self.encoder
            .encode_vec(frame, MAX_OPUS_PACKET_BYTES)
            .map_err(|e| CodecError::Encode(format!("libopus encode: {e}")))
    }
}

impl AudioEncoder for OpusAudioEncoder {
    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, CodecError> {
        self.pending.extend_from_slice(pcm);
        let mut packets = Vec::new();
        while self.pending.len() >= self.frame_samples {
            let frame: Vec<i16> = self.pending.drain(..self.frame_samples).collect();
            let packet = self.encode_exact_frame(&frame)?;
            packets.push(packet);
        }
        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<Vec<u8>>, CodecError> {
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        let mut frame = std::mem::take(&mut self.pending);
        frame.resize(self.frame_samples, 0);
        let packet = self.encode_exact_frame(&frame)?;
        Ok(vec![packet])
    }

    fn reset(&mut self) {
        self.pending.clear();
        let _ = self.encoder.reset_state();
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), CodecError> {
        let bps = i32::try_from(bitrate_bps)
            .unwrap_or(510_000)
            .clamp(6_000, 510_000);
        self.encoder
            .set_bitrate(Bitrate::Bits(bps))
            .map_err(|e| CodecError::InvalidConfig(format!("libopus set_bitrate: {e}")))
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

struct OpusAudioDecoder {
    decoder: Decoder,
    sample_rate: u32,
    channels: usize,
}

impl OpusAudioDecoder {
    fn new(config: &AudioCodecConfig) -> Result<Self, CodecError> {
        let (channels, ch_count, _) = validate_config(config)?;
        let decoder = Decoder::new(config.sample_rate, channels)
            .map_err(|e| CodecError::InvalidConfig(format!("libopus decoder init: {e}")))?;
        Ok(Self {
            decoder,
            sample_rate: config.sample_rate,
            channels: ch_count,
        })
    }
}

impl AudioDecoder for OpusAudioDecoder {
    fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, CodecError> {
        if packet.is_empty() {
            return Ok(Vec::new());
        }
        let samples_per_ch = self
            .decoder
            .get_nb_samples(packet)
            .map_err(|e| CodecError::Decode(format!("libopus get_nb_samples: {e}")))?;
        if samples_per_ch == 0 || samples_per_ch > MAX_DECODED_SAMPLES_PER_CHANNEL {
            return Err(CodecError::Decode(format!(
                "invalid opus packet sample count: {samples_per_ch}"
            )));
        }
        let mut pcm = vec![0i16; samples_per_ch * self.channels];
        let decoded_per_ch = self
            .decoder
            .decode(packet, &mut pcm, false)
            .map_err(|e| CodecError::Decode(format!("libopus decode: {e}")))?;
        pcm.truncate(decoded_per_ch * self.channels);
        Ok(pcm)
    }

    fn conceal(&mut self, frame_samples: usize) -> Result<Vec<i16>, CodecError> {
        let clamped = frame_samples.clamp(1, MAX_DECODED_SAMPLES_PER_CHANNEL);
        let mut pcm = vec![0i16; clamped * self.channels];
        let decoded_per_ch = self
            .decoder
            .decode(&[], &mut pcm, false)
            .map_err(|e| CodecError::Decode(format!("libopus conceal: {e}")))?;
        pcm.truncate(decoded_per_ch * self.channels);
        Ok(pcm)
    }

    fn reset(&mut self) {
        let _ = self.decoder.reset_state();
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

#[derive(Debug)]
struct OpusCodecFactory;

impl AudioCodecFactory for OpusCodecFactory {
    fn name(&self) -> &'static str {
        "opus"
    }

    fn create_encoder(
        &self,
        config: &AudioCodecConfig,
    ) -> Result<Box<dyn AudioEncoder>, CodecError> {
        Ok(Box::new(OpusAudioEncoder::new(config)?))
    }

    fn create_decoder(
        &self,
        config: &AudioCodecConfig,
    ) -> Result<Box<dyn AudioDecoder>, CodecError> {
        Ok(Box::new(OpusAudioDecoder::new(config)?))
    }
}

/// Return the factory for the reference `libopus` audio codec plugin.
pub fn factory() -> Arc<dyn AudioCodecFactory> {
    Arc::new(OpusCodecFactory)
}

#[cfg(test)]
#[path = "tests/lib.rs"]
mod tests;
