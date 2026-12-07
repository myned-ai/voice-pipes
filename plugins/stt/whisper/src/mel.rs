//! `OpenAI` Whisper log-Mel spectrogram frontend (16 kHz mono PCM -> `[1, n_mels, 3000]`).
//!
//! Matches `OpenAI` Whisper / Hugging Face `WhisperFeatureExtractor`:
//! - 30-second window (480,000 samples at 16 kHz), zero-padded or sliced
//! - `n_fft = 400`, `hop_length = 160`, periodic Hann window, center reflect-padding
//! - Slaney-scale mel filterbank (80 bins for v1/v2, 128 bins for v3/turbo)
//! - `log10(max(mel, 1e-10))`, clamped to `max - 8.0`, then `(x + 4.0) / 4.0`

use std::f64::consts::PI;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

/// Whisper expects 16 kHz mono audio.
pub(crate) const SAMPLE_RATE: usize = 16_000;
/// FFT window size (25 ms at 16 kHz).
pub(crate) const N_FFT: usize = 400;
/// STFT hop length (10 ms at 16 kHz).
pub(crate) const HOP_LENGTH: usize = 160;
/// Fixed encoder window length in seconds.
pub(crate) const CHUNK_SECONDS: usize = 30;
/// Samples per 30-second encoder window (`480_000`).
pub(crate) const CHUNK_SAMPLES: usize = SAMPLE_RATE * CHUNK_SECONDS;
/// Mel frames per 30-second encoder window (`3_000`).
pub(crate) const N_FRAMES: usize = CHUNK_SAMPLES / HOP_LENGTH;

const N_FREQ_BINS: usize = N_FFT / 2 + 1; // 201

/// Precomputed Whisper log-Mel extractor (window + mel filterbank).
pub(crate) struct MelExtractor {
    n_mels: usize,
    hann: Vec<f32>,
    /// Row-major `[n_mels, N_FREQ_BINS]`.
    mel_filters: Vec<f32>,
}

impl std::fmt::Debug for MelExtractor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MelExtractor")
            .field("n_mels", &self.n_mels)
            .finish_non_exhaustive()
    }
}

impl MelExtractor {
    /// Build a mel extractor for `n_mels` bins (80 for Whisper v1/v2, 128 for v3/turbo).
    pub(crate) fn new(n_mels: usize) -> Self {
        let hann = periodic_hann_window(N_FFT);
        let mel_filters = build_slaney_mel_filterbank(SAMPLE_RATE, N_FFT, n_mels);
        Self {
            n_mels,
            hann,
            mel_filters,
        }
    }

    /// Number of mel frequency bins (80 or 128).
    #[cfg(test)]
    pub(crate) fn n_mels(&self) -> usize {
        self.n_mels
    }

    /// Compute the Whisper `[1, n_mels, 3000]` log-Mel spectrogram for a single
    /// window of at most `CHUNK_SAMPLES` (30 s) 16 kHz mono samples.
    ///
    /// Shorter inputs are right-padded with zeros; longer inputs are truncated
    /// to 30 s (callers should split longer clips into 30 s chunks first).
    pub(crate) fn extract_chunk(&self, samples: &[f32]) -> Vec<f32> {
        // 1. Pad or truncate to exactly CHUNK_SAMPLES (480,000).
        let mut padded_chunk = vec![0.0_f32; CHUNK_SAMPLES];
        let copy_len = samples.len().min(CHUNK_SAMPLES);
        if let (Some(dst), Some(src)) = (padded_chunk.get_mut(..copy_len), samples.get(..copy_len))
        {
            dst.copy_from_slice(src);
        }

        // 2. Center reflect-pad by N_FFT / 2 on both sides (matches torch.stft center=True).
        let pad = N_FFT / 2;
        let reflected = reflect_pad(&padded_chunk, pad);

        // 3. STFT power spectrum (`|X|^2`) for N_FRAMES = 3000 frames (drop final frame).
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(N_FFT);
        let mut fft_buf = vec![Complex::new(0.0_f32, 0.0_f32); N_FFT];
        let mut magnitudes = vec![0.0_f32; N_FREQ_BINS];

        // Output layout: row-major `[n_mels, N_FRAMES]`.
        let mut mel_spec = vec![0.0_f32; self.n_mels * N_FRAMES];

        for frame_idx in 0..N_FRAMES {
            let start = frame_idx * HOP_LENGTH;
            if let Some(window_slice) = reflected.get(start..start + N_FFT) {
                for ((slot, &sample), &win) in fft_buf
                    .iter_mut()
                    .zip(window_slice.iter())
                    .zip(self.hann.iter())
                {
                    *slot = Complex::new(sample * win, 0.0);
                }
            }
            fft.process(&mut fft_buf);

            for (mag, c) in magnitudes.iter_mut().zip(fft_buf.iter().take(N_FREQ_BINS)) {
                *mag = c.re * c.re + c.im * c.im;
            }

            for mel_idx in 0..self.n_mels {
                let row_start = mel_idx * N_FREQ_BINS;
                let mut energy = 0.0_f32;
                if let Some(filter_row) = self.mel_filters.get(row_start..row_start + N_FREQ_BINS) {
                    for (&w, &p) in filter_row.iter().zip(magnitudes.iter()) {
                        if w != 0.0 {
                            energy += w * p;
                        }
                    }
                }
                if let Some(out) = mel_spec.get_mut(mel_idx * N_FRAMES + frame_idx) {
                    *out = energy.max(1e-10).log10();
                }
            }
        }

        // 4. Dynamic range clamp and Whisper affine normalization.
        let mut max_val = f32::NEG_INFINITY;
        for &v in &mel_spec {
            if v > max_val {
                max_val = v;
            }
        }
        let floor = max_val - 8.0;
        for v in &mut mel_spec {
            *v = (v.max(floor) + 4.0) / 4.0;
        }

        mel_spec
    }
}

/// Periodic Hann window of length `n` (matches `torch.hann_window(n, periodic=True)`).
fn periodic_hann_window(n: usize) -> Vec<f32> {
    let denom = n as f64;
    (0..n)
        .map(|i| {
            let phase = 2.0 * PI * (i as f64) / denom;
            voice_pipes_sdk::options::as_f32(0.5 * (1.0 - phase.cos()))
        })
        .collect()
}

/// Reflect-pad `signal` on both ends by `pad` samples (matches `PyTorch` `reflect` mode).
fn reflect_pad(signal: &[f32], pad: usize) -> Vec<f32> {
    let len = signal.len();
    let mut out = Vec::with_capacity(len + 2 * pad);
    for i in (1..=pad).rev() {
        let idx = i.min(len.saturating_sub(1));
        out.push(signal.get(idx).copied().unwrap_or(0.0));
    }
    out.extend_from_slice(signal);
    for i in 1..=pad {
        let idx = len.saturating_sub(1).saturating_sub(i);
        out.push(signal.get(idx).copied().unwrap_or(0.0));
    }
    out
}

/// Slaney Hz -> Mel conversion (matches `librosa.hz_to_mel(..., htk=False)`).
fn hz_to_mel_slaney(freq: f64) -> f64 {
    const F_MIN: f64 = 0.0;
    const F_SP: f64 = 200.0 / 3.0;
    const MIN_LOG_HZ: f64 = 1000.0;
    const MIN_LOG_MEL: f64 = (MIN_LOG_HZ - F_MIN) / F_SP;
    let logstep = 6.4_f64.ln() / 27.0;

    if freq >= MIN_LOG_HZ {
        MIN_LOG_MEL + (freq / MIN_LOG_HZ).ln() / logstep
    } else {
        (freq - F_MIN) / F_SP
    }
}

/// Slaney Mel -> Hz conversion (matches `librosa.mel_to_hz(..., htk=False)`).
fn mel_to_hz_slaney(mel: f64) -> f64 {
    const F_MIN: f64 = 0.0;
    const F_SP: f64 = 200.0 / 3.0;
    const MIN_LOG_HZ: f64 = 1000.0;
    const MIN_LOG_MEL: f64 = (MIN_LOG_HZ - F_MIN) / F_SP;
    let logstep = 6.4_f64.ln() / 27.0;

    if mel >= MIN_LOG_MEL {
        MIN_LOG_HZ * (logstep * (mel - MIN_LOG_MEL)).exp()
    } else {
        F_MIN + F_SP * mel
    }
}

/// Build Slaney-normalized triangular mel filterbank `[n_mels, n_fft/2 + 1]`.
fn build_slaney_mel_filterbank(sample_rate: usize, n_fft: usize, n_mels: usize) -> Vec<f32> {
    let n_freqs = n_fft / 2 + 1;
    let f_min = 0.0_f64;
    let f_max = (sample_rate as f64) / 2.0;

    let mel_min = hz_to_mel_slaney(f_min);
    let mel_max = hz_to_mel_slaney(f_max);
    let n_points = n_mels + 2;

    let mel_pts: Vec<f64> = (0..n_points)
        .map(|i| mel_min + (mel_max - mel_min) * (i as f64) / ((n_points - 1) as f64))
        .collect();
    let hz_pts: Vec<f64> = mel_pts.iter().map(|&m| mel_to_hz_slaney(m)).collect();

    let fft_freqs: Vec<f64> = (0..n_freqs)
        .map(|i| f_max * (i as f64) / ((n_freqs - 1) as f64))
        .collect();

    let mut weights = vec![0.0_f32; n_mels * n_freqs];

    for m in 0..n_mels {
        let f_left = hz_pts.get(m).copied().unwrap_or(0.0);
        let f_center = hz_pts.get(m + 1).copied().unwrap_or(0.0);
        let f_right = hz_pts.get(m + 2).copied().unwrap_or(0.0);

        let lower_denom = (f_center - f_left).max(1e-12);
        let upper_denom = (f_right - f_center).max(1e-12);
        let enorm = 2.0 / (f_right - f_left).max(1e-12);

        for (k, &freq) in fft_freqs.iter().enumerate() {
            let lower = (freq - f_left) / lower_denom;
            let upper = (f_right - freq) / upper_denom;
            let tri = lower.min(upper).max(0.0) * enorm;
            if let Some(cell) = weights.get_mut(m * n_freqs + k) {
                *cell = voice_pipes_sdk::options::as_f32(tri);
            }
        }
    }

    weights
}
