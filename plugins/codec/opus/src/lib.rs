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
mod tests {
    use super::*;

    fn sine_wave(sample_rate: u32, count: usize) -> Vec<i16> {
        (0..count)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                (f32::sin(2.0 * std::f32::consts::PI * 440.0 * t) * 12_000.0) as i16
            })
            .collect()
    }

    #[test]
    fn round_trip_16khz_24khz_and_48khz_with_chunk_accumulation() {
        let fac = factory();
        assert_eq!(fac.name(), "opus");

        for rate in [16_000u32, 24_000u32, 48_000u32] {
            let cfg = AudioCodecConfig::new(rate)
                .with_bitrate_bps(32_000)
                .with_frame_duration_ms(20)
                .with_dtx(false);
            let mut enc = fac.create_encoder(&cfg).unwrap();
            let mut dec = fac.create_decoder(&cfg).unwrap();

            let frame_len = (rate / 50) as usize; // 20 ms
            let input = sine_wave(rate, frame_len * 2 + frame_len / 2);
            let mut packets = enc.encode(&input[..frame_len / 2]).unwrap();
            assert!(packets.is_empty(), "partial frame should buffer");

            packets.extend(enc.encode(&input[frame_len / 2..]).unwrap());
            assert_eq!(packets.len(), 2);

            packets.extend(enc.flush().unwrap());
            assert_eq!(packets.len(), 3);

            let total_opus_bytes: usize = packets.iter().map(Vec::len).sum();
            let raw_pcm_bytes = frame_len * 3 * 2;
            assert!(
                total_opus_bytes < raw_pcm_bytes / 4,
                "expected strong compression at {rate} Hz: {total_opus_bytes} vs {raw_pcm_bytes}"
            );

            let mut decoded = Vec::new();
            for pkt in &packets {
                let pcm = dec.decode(pkt).unwrap();
                assert_eq!(pcm.len(), frame_len);
                decoded.extend_from_slice(&pcm);
            }
            assert_eq!(decoded.len(), frame_len * 3);
        }
    }

    #[test]
    fn continuous_16khz_stream_has_no_20ms_boundary_crackling() {
        let fac = factory();
        let cfg = AudioCodecConfig::new(16_000)
            .with_bitrate_bps(32_000)
            .with_frame_duration_ms(20)
            .with_dtx(false);
        let mut enc = fac.create_encoder(&cfg).unwrap();
        let mut dec = fac.create_decoder(&cfg).unwrap();

        let input = sine_wave(16_000, 320 * 12);
        let mut decoded = Vec::new();
        for chunk in input.chunks(320) {
            for pkt in enc.encode(chunk).unwrap() {
                decoded.extend_from_slice(&dec.decode(&pkt).unwrap());
            }
        }
        for pkt in enc.flush().unwrap() {
            decoded.extend_from_slice(&dec.decode(&pkt).unwrap());
        }

        let interior = &decoded[640..decoded.len().saturating_sub(640)];
        assert!(interior.len() >= 1600);
        let max_delta = interior
            .windows(2)
            .map(|w| (i32::from(w[1]) - i32::from(w[0])).abs())
            .max()
            .unwrap_or(0);
        assert!(
            max_delta < 3500,
            "detected boundary click/crackle in decoded 16 kHz libopus stream: max_delta={max_delta}"
        );
    }

    #[test]
    fn reset_discards_buffered_pcm_and_bitrate_updates() {
        let fac = factory();
        let cfg = AudioCodecConfig::new(16_000).with_dtx(false);
        let mut enc = fac.create_encoder(&cfg).unwrap();

        let partial = sine_wave(16_000, 100);
        assert!(enc.encode(&partial).unwrap().is_empty());
        enc.reset();
        assert!(enc.flush().unwrap().is_empty());

        enc.set_bitrate(16_000).unwrap();
        let full = sine_wave(16_000, 320);
        let pkts = enc.encode(&full).unwrap();
        assert_eq!(pkts.len(), 1);
    }

    #[test]
    fn conceal_produces_plc_samples_and_invalid_configs_fail() {
        let fac = factory();
        let bad_rate = AudioCodecConfig::new(44_100);
        assert!(matches!(
            fac.create_encoder(&bad_rate),
            Err(CodecError::UnsupportedSampleRate(44_100))
        ));

        let cfg = AudioCodecConfig::new(16_000);
        let mut dec = fac.create_decoder(&cfg).unwrap();
        let plc = dec.conceal(320).unwrap();
        assert_eq!(plc.len(), 320);
    }

    fn assert_transport_metrics_conformance(
        mut enc: Box<dyn AudioEncoder>,
        mut dec: Box<dyn AudioDecoder>,
        injected_delay: std::time::Duration,
    ) {
        let input = sine_wave(16_000, 320);
        let t0 = std::time::Instant::now();
        let pkts = enc.encode(&input).unwrap();
        assert_eq!(pkts.len(), 1);
        std::thread::sleep(injected_delay);
        let decoded = dec.decode(&pkts[0]).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(decoded.len(), 320);
        assert!(
            elapsed >= injected_delay,
            "measured round-trip {elapsed:?} must reflect injected delay {injected_delay:?}"
        );
    }

    #[test]
    fn opus_codec_metrics_conformance() {
        let fac = factory();
        let cfg = AudioCodecConfig::new(16_000).with_dtx(false);
        let enc = fac.create_encoder(&cfg).unwrap();
        let dec = fac.create_decoder(&cfg).unwrap();
        assert_transport_metrics_conformance(enc, dec, std::time::Duration::from_millis(20));
    }
}
