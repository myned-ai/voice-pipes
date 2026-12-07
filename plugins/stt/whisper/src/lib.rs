//! `OpenAI` Whisper speech-to-text -- local ONNX inference (CPU & CUDA).
//!
//! A voice-pipes recogniser plugin designed for high-accuracy batch / utterance-level
//! transcription and TTS round-trip WER/CER benchmarking.
//!
//! The binary registers [`factory`] and [`wizard_choices`];
//! `[stt] provider = "whisper"` selects it.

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

mod decoder;
mod encoder;
mod mel;
mod wizard;

pub use wizard::wizard_choices;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tracing::{info, instrument};

use voice_pipes_onnx::{PooledSlot, SessionPool};
use voice_pipes_sdk::audio::i16_to_f32;
use voice_pipes_sdk::component::{
    Component, ComponentCore, ComponentKind, CoreComponent, DeviceInfo,
};
use voice_pipes_sdk::{
    AudioChunk, AudioFrame, BuildContext, BuildError, CancellationToken, ConfigError,
    InferenceMetrics, RecognitionRequest, SttCapability, SttConfig, SttError, SttFactory,
    SttProvider, TranscriptionResult, WarmUpScope,
};

use decoder::WhisperDecoder;
use encoder::WhisperEncoder;
use mel::{CHUNK_SAMPLES, MelExtractor, SAMPLE_RATE};

/// Default pool size (Whisper models are large; 1 slot avoids OOM by default).
const DEFAULT_POOL_SIZE: usize = 1;
/// Default intra-op threads per ONNX session (overridable via `VP_ORT_THREADS`).
const DEFAULT_THREADS: usize = 4;
/// Default max generated tokens per 30-second chunk.
const DEFAULT_MAX_NEW_TOKENS: usize = 224;
/// Hard ceiling on buffered audio per utterance (5 minutes at 16 kHz).
const MAX_BUFFER_SECS: usize = 300;
const MAX_BUFFER_SAMPLES: usize = SAMPLE_RATE * MAX_BUFFER_SECS;

/// Open one of Whisper's ONNX graphs through the shared opener (`VP_ORT_EP`
/// selects CPU vs CUDA in `ort-cuda` builds).
fn open_session(
    path: &Path,
    threads: usize,
    what: &str,
) -> Result<ort::session::Session, SttError> {
    let options = voice_pipes_onnx::SessionOptions::new(threads)
        .with_target(voice_pipes_onnx::ExecutionTarget::from_env());
    voice_pipes_onnx::open_session(path, &options)
        .map_err(|e| SttError::ModelLoadFailed(format!("Whisper {what}: {e}")))
}

/// Search `model_dir` and `model_dir/onnx` for the first existing candidate filename.
fn find_model_file(model_dir: &Path, candidates: &[&str]) -> Option<PathBuf> {
    let onnx_dir = model_dir.join("onnx");
    for name in candidates {
        let direct = model_dir.join(name);
        if direct.exists() {
            return Some(direct);
        }
        let nested = onnx_dir.join(name);
        if nested.exists() {
            return Some(nested);
        }
    }
    None
}

// ── Session pool ───────────────────────────────────────────────────

/// One complete set of ONNX sessions for the Whisper pipeline.
enum SessionSet {
    Onnx {
        mel: MelExtractor,
        encoder: Box<WhisperEncoder>,
        decoder: Box<WhisperDecoder>,
    },
    #[cfg(test)]
    Fake {
        delay: Duration,
        reply_words: String,
    },
}

impl SessionSet {
    fn new(model_dir: &Path, threads: usize, language: &str, task: &str) -> Result<Self, SttError> {
        let encoder_candidates = [
            "encoder_model.onnx",
            "encoder_model_fp16.onnx",
            "encoder_model_quantized.onnx",
            "encoder_model_int8.onnx",
        ];
        let encoder_path = find_model_file(model_dir, &encoder_candidates).ok_or_else(|| {
            SttError::ModelLoadFailed(format!(
                "expected encoder_model.onnx (or _fp16/_quantized/_int8) in {} or {}/onnx",
                model_dir.display(),
                model_dir.display()
            ))
        })?;

        let decoder_candidates = [
            "decoder_model_merged.onnx",
            "decoder_model_merged_fp16.onnx",
            "decoder_model_merged_quantized.onnx",
            "decoder_model_merged_int8.onnx",
            "decoder_model.onnx",
            "decoder_model_quantized.onnx",
        ];
        let decoder_path = find_model_file(model_dir, &decoder_candidates).ok_or_else(|| {
            SttError::ModelLoadFailed(format!(
                "expected decoder_model_merged.onnx (or decoder_model.onnx) in {} or {}/onnx",
                model_dir.display(),
                model_dir.display()
            ))
        })?;

        let tokenizer_path = find_model_file(model_dir, &["tokenizer.json"]).ok_or_else(|| {
            SttError::ModelLoadFailed(format!(
                "expected tokenizer.json in {}",
                model_dir.display()
            ))
        })?;

        let decoder = Box::new(WhisperDecoder::new(
            &decoder_path,
            &tokenizer_path,
            threads,
            language,
            task,
        )?);
        let fallback_n_mels = decoder.inferred_n_mels();
        let encoder = Box::new(WhisperEncoder::new(
            &encoder_path,
            threads,
            fallback_n_mels,
        )?);
        let mel = MelExtractor::new(encoder.n_mels());

        Ok(Self::Onnx {
            mel,
            encoder,
            decoder,
        })
    }

    fn warm_up(&mut self, silence: &[f32]) -> Result<(), SttError> {
        match self {
            Self::Onnx {
                mel,
                encoder,
                decoder,
            } => {
                let features = mel.extract_chunk(silence);
                let enc_out = encoder.encode(&features)?;
                decoder.warm_up(&enc_out)
            }
            #[cfg(test)]
            Self::Fake { .. } => Ok(()),
        }
    }

    /// Transcribe 16 kHz mono f32 audio (automatically chunked into 30 s windows).
    fn transcribe(&mut self, samples: &[f32], max_new_tokens: usize) -> Result<String, SttError> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        match self {
            Self::Onnx {
                mel,
                encoder,
                decoder,
            } => {
                let mut parts: Vec<String> = Vec::new();
                for chunk in samples.chunks(CHUNK_SAMPLES) {
                    let features = mel.extract_chunk(chunk);
                    let enc_out = encoder.encode(&features)?;
                    let tokens = decoder.decode(&enc_out, max_new_tokens)?;
                    let text = decoder.detokenize(&tokens)?;
                    if !text.is_empty() {
                        parts.push(text);
                    }
                }
                Ok(parts.join(" "))
            }
            #[cfg(test)]
            Self::Fake { delay, reply_words } => {
                if !delay.is_zero() {
                    std::thread::sleep(*delay);
                }
                Ok(reply_words.clone())
            }
        }
    }
}

fn build_pool(
    model_dir: &Path,
    pool_size: usize,
    threads: usize,
    language: &str,
    task: &str,
) -> Result<SessionPool<SessionSet>, SttError> {
    let pool_size = pool_size.max(1);
    let mut sets = Vec::with_capacity(pool_size);
    for _ in 0..pool_size {
        sets.push(SessionSet::new(model_dir, threads, language, task)?);
    }
    SessionPool::new(sets, "whisper")
        .map_err(|e| SttError::ModelLoadFailed(format!("Whisper session pool: {e}")))
}

// ── Provider ───────────────────────────────────────────────────────

/// Local ONNX `OpenAI` Whisper STT provider.
pub(crate) struct WhisperStt {
    pool: Arc<SessionPool<SessionSet>>,
    language: String,
    max_new_tokens: usize,
    core: Arc<ComponentCore>,
}

impl std::fmt::Debug for WhisperStt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WhisperStt")
            .field("pool_size", &self.pool.size())
            .field("language", &self.language)
            .field("max_new_tokens", &self.max_new_tokens)
            .finish_non_exhaustive()
    }
}

impl WhisperStt {
    /// Load a Whisper ONNX model directory with explicit options.
    pub(crate) fn with_options(
        model_dir: &Path,
        pool_size: usize,
        threads: usize,
        language: String,
        task: String,
        max_new_tokens: usize,
    ) -> Result<Self, SttError> {
        let core = Arc::new(ComponentCore::new("stt:whisper", ComponentKind::Stt));
        let pool = match build_pool(model_dir, pool_size, threads, &language, &task) {
            Ok(p) => p,
            Err(e) => {
                core.mark_unhealthy(format!("model load failed: {e}"));
                return Err(e);
            }
        };

        info!(
            model_dir = %model_dir.display(),
            pool_size = pool.size(),
            threads,
            language = %language,
            task = %task,
            "Whisper ONNX STT loaded"
        );

        Ok(Self {
            pool: Arc::new(pool),
            language,
            max_new_tokens,
            core,
        })
    }

    #[cfg(test)]
    pub(crate) fn fake(delay: Duration, reply_words: impl Into<String>, pool_size: usize) -> Self {
        let reply = reply_words.into();
        let sets: Vec<SessionSet> = (0..pool_size.max(1))
            .map(|_| SessionSet::Fake {
                delay,
                reply_words: reply.clone(),
            })
            .collect();
        let core = Arc::new(ComponentCore::new("stt:whisper", ComponentKind::Stt));
        let pool = SessionPool::new(sets, "whisper").expect("non-empty fake pool");
        Self {
            pool: Arc::new(pool),
            language: "en".into(),
            max_new_tokens: DEFAULT_MAX_NEW_TOKENS,
            core,
        }
    }

    async fn checkout_slot(
        &self,
        slot_wait: Option<Duration>,
    ) -> Result<PooledSlot<SessionSet>, SttError> {
        match slot_wait {
            Some(wait) => self.pool.checkout_within(wait).await,
            None => self.pool.checkout().await,
        }
        .map_err(SttError::busy)
    }
}

#[async_trait]
impl SttProvider for WhisperStt {
    async fn device_info(&self) -> Option<DeviceInfo> {
        let (runs_on, detail) = voice_pipes_onnx::ExecutionTarget::from_env().device_report();
        Some(DeviceInfo::config(runs_on, detail))
    }

    #[instrument(skip_all, fields(provider = "whisper"))]
    async fn warm_up(&self) -> Result<(), SttError> {
        let mut held = Vec::with_capacity(self.pool.size());
        for _ in 0..self.pool.size() {
            held.push(self.pool.checkout().await.map_err(SttError::busy)?);
        }
        tokio::task::spawn_blocking(move || -> Result<(), SttError> {
            let silence = vec![0.0_f32; SAMPLE_RATE];
            for set in &mut held {
                set.warm_up(&silence)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| SttError::InferenceFailed(format!("warm-up task join: {e}")))?
    }

    fn warm_up_scope(&self) -> WarmUpScope {
        WarmUpScope::PerProcess
    }

    #[instrument(skip_all, fields(provider = "whisper", samples = audio_frame.samples.len()))]
    async fn transcribe(&self, audio_frame: &AudioFrame) -> Result<TranscriptionResult, SttError> {
        let start = Instant::now();
        let mut pooled = self.pool.checkout().await.map_err(SttError::busy)?;

        let raw_samples = audio_frame.samples.clone();
        let channels = audio_frame.channels;
        let sample_rate = audio_frame.sample_rate;
        let max_new_tokens = self.max_new_tokens;
        let language = self.language.clone();

        let (_pooled, result) = tokio::task::spawn_blocking(move || {
            let result = (|| -> Result<TranscriptionResult, SttError> {
                let samples = voice_pipes_sdk::audio::mono_f32_at(
                    &raw_samples,
                    channels,
                    sample_rate,
                    16_000,
                )
                .map_err(|e| SttError::InvalidAudio(e.to_string()))?;

                let text = pooled.transcribe(&samples, max_new_tokens)?;

                let total_audio_secs = samples.len() as f64 / 16_000.0;
                let end_time = Duration::from_secs_f64(total_audio_secs);
                let elapsed = start.elapsed();
                let metrics = InferenceMetrics::measured(total_audio_secs, elapsed, 1)
                    .with_delay_floor_ms(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));

                Ok(TranscriptionResult::new(text, true)
                    .with_language(Some(language))
                    .with_start_time(Some(Duration::ZERO))
                    .with_end_time(Some(end_time))
                    .with_inference_metrics(Some(metrics)))
            })();
            (pooled, result)
        })
        .await
        .map_err(|e| {
            let err = SttError::InferenceFailed(format!("task join: {e}"));
            self.core.record_error(&err);
            err
        })?;

        match &result {
            Ok(_) => self.core.record_ok(start.elapsed()),
            Err(e) => self.core.record_error(e),
        }
        result
    }

    #[instrument(skip_all, fields(provider = "whisper"))]
    async fn transcribe_stream(
        &self,
        request: RecognitionRequest,
        mut audio_rx: tokio::sync::mpsc::Receiver<AudioChunk>,
        tx: tokio::sync::mpsc::Sender<TranscriptionResult>,
        cancel: CancellationToken,
    ) -> Result<(), SttError> {
        let slot_wait = request.slot_wait;
        let max_new_tokens = self.max_new_tokens;
        let expected_sr = self.expected_sample_rate();

        let mut f32_buffer: Vec<f32> = Vec::new();
        let mut segment_index: u32 = 0;

        while !cancel.is_cancelled() {
            let mut stream_ended = false;
            let mut is_final;

            let maybe_chunk = tokio::select! {
                () = cancel.cancelled() => break,
                msg = audio_rx.recv() => msg,
            };

            if let Some(chunk) = maybe_chunk {
                f32_buffer.extend(i16_to_f32(&chunk.samples));
                is_final = chunk.is_last;

                // Drain already-queued frames up to the utterance boundary.
                for _ in 0..audio_rx.len() {
                    if is_final {
                        break;
                    }
                    let Ok(extra) = audio_rx.try_recv() else {
                        break;
                    };
                    f32_buffer.extend(i16_to_f32(&extra.samples));
                    is_final = extra.is_last;
                }
            } else {
                stream_ended = true;
                is_final = true;
            }

            if f32_buffer.len() > MAX_BUFFER_SAMPLES {
                let drop = f32_buffer.len() - MAX_BUFFER_SAMPLES;
                f32_buffer.drain(..drop);
                tracing::warn!(
                    dropped_samples = drop,
                    cap_secs = MAX_BUFFER_SECS,
                    "Whisper audio buffer hit cap; dropping oldest audio"
                );
            }

            if !is_final || f32_buffer.is_empty() {
                if stream_ended {
                    break;
                }
                continue;
            }

            let samples = std::mem::take(&mut f32_buffer);
            let total_audio_secs = samples.len() as f64 / f64::from(expected_sr);

            let mut pooled = self.checkout_slot(slot_wait).await?;
            let inference_start = Instant::now();

            let result =
                tokio::task::spawn_blocking(move || pooled.transcribe(&samples, max_new_tokens))
                    .await
                    .map_err(|e| {
                        let err = SttError::InferenceFailed(format!("task join: {e}"));
                        self.core.record_error(&err);
                        err
                    })?;

            let elapsed = inference_start.elapsed();
            let text = match result {
                Ok(t) => {
                    self.core.record_ok(elapsed);
                    t
                }
                Err(e) => {
                    self.core.record_error(&e);
                    return Err(e);
                }
            };

            let metrics = InferenceMetrics::measured(total_audio_secs, elapsed, 1)
                .with_delay_floor_ms(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
            let _ = tx
                .send(
                    TranscriptionResult::new(text, true)
                        .with_language(Some(self.language.clone()))
                        .with_segment_index(segment_index)
                        .with_start_time(Some(Duration::ZERO))
                        .with_inference_metrics(Some(metrics)),
                )
                .await;

            segment_index = segment_index.saturating_add(1);
            if stream_ended {
                break;
            }
        }

        Ok(())
    }

    fn concurrent_capacity(&self) -> Option<usize> {
        Some(self.pool.size())
    }

    fn expected_sample_rate(&self) -> u32 {
        16_000
    }

    fn name(&self) -> &'static str {
        "whisper"
    }

    fn needs_flush_silence(&self) -> bool {
        false
    }

    fn capabilities(&self) -> HashSet<SttCapability> {
        HashSet::new()
    }

    fn as_component(&self) -> Option<Arc<dyn Component>> {
        Some(Arc::new(CoreComponent::new(Arc::clone(&self.core))))
    }
}

// ── Factory ────────────────────────────────────────────────────────

/// The factory the binary registers for `[stt] provider = "whisper"`.
pub fn factory() -> Box<dyn SttFactory> {
    Box::new(WhisperFactory)
}

#[derive(Debug)]
struct WhisperFactory;

impl SttFactory for WhisperFactory {
    fn name(&self) -> &'static str {
        "whisper"
    }

    fn is_local(&self) -> bool {
        true
    }

    fn validate(&self, cfg: &SttConfig) -> Vec<ConfigError> {
        WhisperOptions::read(cfg).err().unwrap_or_default()
    }

    fn build(
        &self,
        cfg: &SttConfig,
        _ctx: &BuildContext<'_>,
    ) -> Result<Box<dyn SttProvider>, BuildError> {
        let default_dir = PathBuf::from("models/whisper-large-v3");
        let model_dir = cfg.model_dir.as_deref().unwrap_or(&default_dir);

        let options = WhisperOptions::read(cfg).map_err(voice_pipes_sdk::options::refused)?;
        let provider = WhisperStt::with_options(
            model_dir,
            options.pool_size,
            options.threads,
            options.language,
            options.task,
            options.max_new_tokens,
        )?;
        Ok(Box::new(provider))
    }
}

struct WhisperOptions {
    pool_size: usize,
    threads: usize,
    language: String,
    task: String,
    max_new_tokens: usize,
}

impl WhisperOptions {
    fn read(cfg: &SttConfig) -> Result<Self, Vec<ConfigError>> {
        let mut o = cfg.options();
        let default_threads = voice_pipes_onnx::intra_threads_from_env(DEFAULT_THREADS);
        let pool_size = o.usize_in("pool_size", 1..=32, DEFAULT_POOL_SIZE);
        let threads = o.usize_in("threads", 0..=256, default_threads);
        let max_new_tokens = o.usize_in("max_new_tokens", 1..=1_024, DEFAULT_MAX_NEW_TOKENS);
        let language = o.string("language").unwrap_or_else(|| "en".into());
        let task = o.string("task").unwrap_or_else(|| "transcribe".into());
        let mut errs = match o.finish() {
            Ok(()) => Vec::new(),
            Err(e) => e,
        };
        if language.is_empty() || !language.chars().all(|c| c.is_ascii_lowercase()) {
            errs.push(ConfigError::new(
                "stt.options.language",
                format!("expected lowercase ISO language code (e.g. 'en', 'de'), got '{language}'"),
            ));
        }
        if task != "transcribe" && task != "translate" {
            errs.push(ConfigError::new(
                "stt.options.task",
                format!("expected 'transcribe' or 'translate', got '{task}'"),
            ));
        }
        if !errs.is_empty() {
            return Err(errs);
        }
        Ok(Self {
            pool_size,
            threads,
            language,
            task,
            max_new_tokens,
        })
    }
}

#[cfg(test)]
#[path = "tests/lib.rs"]
mod tests;
