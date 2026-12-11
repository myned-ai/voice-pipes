//! Pipecat Smart Turn v3 -- audio-only semantic end-of-turn classifier, as
//! a voice-pipes turn detector plugin. The binary registers [`factory`]
//! and [`wizard_choices`]; `[turn_detection] mode = "smart"` selects it.
//!
//! Wraps a Whisper-style ONNX model fed [1, 80, 800] log-mel features
//! (see `mel`) computed from
//! the most recent 8 s of 16 kHz speech; it outputs the probability
//! that the user has finished their turn. This is a generic semantic endpointer that works with
//! any recogniser -- Nemotron, Parakeet,
//! `AssemblyAI`, etc. -- and plugs in beside the existing silence-timeout
//! and provider-signal detectors.
//!
//! Model: <https://github.com/pipecat-ai/smart-turn> (Apache-2.0).
//!
//! Integration points:
//! * Implements [`TurnDetector`], so the engine's STT stage treats it
//!   like any other detector.
//! * Implements [`TurnDetectorFactory`] so it is selected via
//!   `[turn_detection] mode = "smart"` in TOML.
//! * Audio is fed via the trait's `feed_audio` hook from the STT task,
//!   so we never reach back into the audio pipeline directly.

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

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use ort::session::Session;
use ort::value::Tensor;
use parking_lot::Mutex;

use voice_pipes_onnx::SessionPool;
use voice_pipes_sdk::turn::{TurnConfig, TurnDetector, TurnDetectorFactory, TurnSignal};
use voice_pipes_sdk::{ConfigError, TranscriptionResult};

mod mel;
mod silence;
mod wizard;

pub use wizard::wizard_choices;

/// The factory the binary registers.
pub fn factory() -> Box<dyn TurnDetectorFactory> {
    Box::new(SmartTurnFactory)
}

/// What the model's output tensor holds, as `smart_output` declares it.
///
/// The output is not inspected to find out: a value between 0 and 1 could
/// be a probability or a logit, and the two give different answers. Whoever
/// picks the model says which it emits, and an output that does not fit
/// what was declared is an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum OutputKind {
    /// One value, the completion probability: the sigmoid is inside the
    /// graph. Pipecat's Smart Turn v3 exports.
    Probability,
    /// One value, the completion logit: the sigmoid is applied here.
    Logit,
    /// Two values, `[incomplete, complete]` logits: a softmax is applied
    /// here.
    ClassLogits,
}

impl OutputKind {
    const NAMES: &'static [&'static str] = &["probability", "logit", "class_logits"];
    const DEFAULT: &'static str = "probability";

    fn named(name: &str) -> Option<Self> {
        match name {
            "probability" => Some(Self::Probability),
            "logit" => Some(Self::Logit),
            "class_logits" => Some(Self::ClassLogits),
            _ => None,
        }
    }

    /// The completion probability in `output`, read as this kind. An output
    /// of another shape, or a declared probability outside `[0, 1]`, is the
    /// wrong `smart_output` for the model.
    pub(crate) fn completion_probability(self, output: &[f32]) -> anyhow::Result<f32> {
        match (self, output) {
            (Self::Probability, &[p]) if (0.0..=1.0).contains(&p) => Ok(p),
            (Self::Probability, &[p]) => Err(anyhow::anyhow!(
                "smart-turn: the model answered {p}, which is not a probability; \
                 if it emits a logit, set turn_detection.smart_output = \"logit\""
            )),
            (Self::Logit, &[logit]) => Ok(1.0 / (1.0 + (-logit).exp())),
            (Self::ClassLogits, &[incomplete, complete]) => {
                // Shifted by the larger so neither exponential overflows.
                let m = incomplete.max(complete);
                let complete = (complete - m).exp();
                Ok(complete / ((incomplete - m).exp() + complete))
            }
            (kind, other) => Err(anyhow::anyhow!(
                "smart-turn: the model answered {} value(s), and turn_detection.smart_output \
                 = \"{}\" expects {}; set smart_output to what the model emits ({})",
                other.len(),
                kind.name(),
                if kind == Self::ClassLogits {
                    "two"
                } else {
                    "one"
                },
                Self::NAMES.join(", "),
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Probability => "probability",
            Self::Logit => "logit",
            Self::ClassLogits => "class_logits",
        }
    }
}

const TARGET_SAMPLE_RATE: u32 = 16_000;
const DEFAULT_THRESHOLD: f32 = 0.5;
const DEFAULT_WINDOW_SECS: u32 = 8;
const DEFAULT_MIN_AUDIO_MS: u64 = 500;
const DEFAULT_POOL_SIZE: usize = 2;
const DEFAULT_THREADS: usize = 2;
/// Accepted `smart_window_secs`. The model reads the last 8 s, so a longer
/// window would hold audio it never sees.
const WINDOW_SECS: std::ops::RangeInclusive<u64> = 1..=8;
/// Accepted `smart_min_audio_ms`.
const MIN_AUDIO_MS: std::ops::RangeInclusive<u64> = 0..=10_000;
/// Accepted `smart_pool_size`.
const POOL_SIZE_RANGE: std::ops::RangeInclusive<usize> = 1..=128;
/// Accepted `smart_threads` (`0` lets ONNX Runtime choose).
const THREADS_RANGE: std::ops::RangeInclusive<usize> = 0..=256;

/// Shortest pause worth asking the model about.
///
/// `evaluate` is called on every interim transcript and on every tick of the
/// silence timer, but a pause this brief is never an end of turn: the user is
/// still mid-word. Running the model anyway costs a full Whisper-style
/// inference per interim result, which saturates the blocking pool and
/// starves the STT and VAD tasks sharing it -- the transcript then lags, the
/// final chunk is never sent, and the session hangs in "speaking".
const MIN_SILENCE_FOR_INFERENCE: Duration = Duration::from_millis(250);

/// Clears the in-flight flag however the evaluation ends, including a panic
/// inside the blocking closure.
struct InFlightGuard(Arc<AtomicBool>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Decide whether this evaluation should reach the model, and claim the
/// single inference slot if so.
///
/// `None` means skip: there is nothing to classify, the pause is too short to
/// be an end of turn, or another evaluation is already running. Each skip is
/// one ONNX inference that does not land on the blocking pool.
fn claim_inference(
    text: &str,
    silence: Duration,
    min_silence: Duration,
    in_flight: &Arc<AtomicBool>,
) -> Option<InFlightGuard> {
    // Nothing said yet -- running on pure silence wastes compute and biases
    // the probability.
    if text.trim().is_empty() {
        return None;
    }
    if silence < min_silence {
        return None;
    }
    // One inference at a time. Interim results arrive faster than the model
    // runs, so without this the blocking pool fills with redundant
    // evaluations of nearly identical audio.
    in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()?;
    Some(InFlightGuard(Arc::clone(in_flight)))
}

// ── Detector ────────────────────────────────────────────────

/// What the detector asks of the model: the probability that the turn is
/// complete, given Smart Turn v3's `[1, 80, 800]` log-mel features.
pub(crate) trait CompletionModel: Send {
    fn probability(&mut self, features: Vec<f32>) -> anyhow::Result<f32>;
}

/// The ONNX export behind [`CompletionModel`].
struct OnnxModel {
    session: Session,
    input_name: String,
    output: OutputKind,
}

impl CompletionModel for OnnxModel {
    fn probability(&mut self, features: Vec<f32>) -> anyhow::Result<f32> {
        let tensor = Tensor::from_array(([1_usize, mel::N_MELS, mel::N_FRAMES], features))
            .map_err(|e| anyhow::anyhow!("smart-turn input tensor: {e}"))?;
        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => tensor])
            .map_err(|e| anyhow::anyhow!("smart-turn run: {e}"))?;

        // An export without an output is an error, not a panic.
        let output = outputs
            .values()
            .next()
            .ok_or_else(|| anyhow::anyhow!("smart-turn export has no output"))?;
        let (_shape, data) = output
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow::anyhow!("smart-turn extract output: {e}"))?;

        self.output.completion_probability(data)
    }
}

/// Shared pool wrapper around [`OnnxModel`] so per-session [`SmartTurnDetector`]
/// instances check out a pooled ONNX session only during `evaluate`.
struct PooledOnnxModel(Arc<SessionPool<OnnxModel>>);

impl CompletionModel for PooledOnnxModel {
    fn probability(&mut self, features: Vec<f32>) -> anyhow::Result<f32> {
        let mut slot = self
            .0
            .checkout_blocking()
            .map_err(|e| anyhow::anyhow!("smart-turn session pool: {e}"))?;
        slot.get_mut().probability(features)
    }
}

type SmartPoolKey = (PathBuf, usize, usize, OutputKind);
type SmartPoolCache = Mutex<HashMap<SmartPoolKey, Arc<SessionPool<OnnxModel>>>>;

fn shared_smart_pools() -> &'static SmartPoolCache {
    static POOLS: OnceLock<SmartPoolCache> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_single_onnx_model(
    model_path: &Path,
    threads: usize,
    output: OutputKind,
    run_probe: bool,
) -> anyhow::Result<OnnxModel> {
    // CPU only, whatever VP_ORT_EP says: one small inference per pause,
    // where a GPU round trip costs more than the inference.
    let session =
        voice_pipes_onnx::open_session(model_path, &voice_pipes_onnx::SessionOptions::new(threads))
            .map_err(|e| anyhow::anyhow!("smart-turn: {e}"))?;

    // Smart Turn v3's input is the Whisper feature-extractor tensor
    // `input_features`; fall back to that name when introspection fails.
    let input_name = session
        .inputs()
        .first()
        .map_or_else(|| "input_features".to_string(), |i| i.name().to_string());
    let mut model = OnnxModel {
        session,
        input_name,
        output,
    };

    if run_probe {
        // Fail-loud guard: probe the model with the exact [1, 80, 800] log-mel
        // tensor we feed at runtime. An incompatible model (Smart Turn v2, or any
        // non-Whisper export) errors HERE at startup instead of silently failing
        // every inference and degrading to the silence-timeout fallback for a
        // whole session (the regression this replaces). So does a model whose
        // output is not of the shape `smart_output` declares.
        model
            .probability(mel::log_mel_features(&vec![0.0f32; mel::SAMPLE_RATE]))
            .map_err(|e| {
                anyhow::anyhow!(
                    "smart-turn model at {} did not answer the Whisper log-mel input \
                     [1, {}, {}] as configured — incompatible model (expected Smart \
                     Turn v3, e.g. smart-turn-v3.2-cpu.onnx) or the wrong \
                     smart_output for it. Inference error: {e}",
                    model_path.display(),
                    mel::N_MELS,
                    mel::N_FRAMES,
                )
            })?;
    }
    Ok(model)
}

fn get_or_build_smart_pool(
    model_path: &Path,
    pool_size: usize,
    threads: usize,
    output: OutputKind,
) -> anyhow::Result<Arc<SessionPool<OnnxModel>>> {
    let key = (model_path.to_path_buf(), pool_size, threads, output);
    if let Some(found) = shared_smart_pools().lock().get(&key) {
        return Ok(Arc::clone(found));
    }

    let mut models = Vec::with_capacity(pool_size);
    for idx in 0..pool_size {
        models.push(load_single_onnx_model(
            model_path,
            threads,
            output,
            idx == 0,
        )?);
    }
    let pool = Arc::new(
        SessionPool::new(models, "Smart Turn sessions")
            .map_err(|e| anyhow::anyhow!("smart-turn pool: {e}"))?,
    );
    let mut cache = shared_smart_pools().lock();
    let entry = cache.entry(key).or_insert_with(|| Arc::clone(&pool));
    Ok(Arc::clone(entry))
}

/// Smart Turn v3 detector.
///
/// Maintains a rolling buffer of the most recent `window_samples` of
/// 16 kHz mono f32 audio (normalised to `[-1.0, 1.0]`) for the current
/// turn. Each call to [`evaluate`](TurnDetector::evaluate) runs the model
/// when there is enough buffered speech and a non-empty partial transcript;
/// the silence timeout is the hard fallback.
///
/// The model and the audio are behind separate locks: the STT task feeds
/// audio while an inference runs, and must not wait for it.
pub(crate) struct SmartTurnDetector {
    model: Arc<Mutex<Box<dyn CompletionModel>>>,
    ring: Arc<Mutex<Window>>,
    /// What the model last said, and about which audio.
    last_answer: Arc<Mutex<Option<Answer>>>,
    threshold: f32,
    window_samples: usize,
    min_audio_samples: usize,
    fallback_timeout: Duration,
    /// Set while one inference is running, so overlapping `evaluate` calls
    /// skip instead of queueing another model run behind it.
    inference_in_flight: Arc<AtomicBool>,
}

/// The current turn's audio, and how many times it has changed.
#[derive(Debug, Default)]
struct Window {
    samples: VecDeque<f32>,
    /// Counts every change to `samples`, so an answer can be matched to
    /// the audio it was about.
    revision: u64,
}

/// The model's answer about one state of the window.
#[derive(Debug, Clone, Copy)]
struct Answer {
    revision: u64,
    /// How much of the window the model was shown.
    shown: usize,
    probability: f32,
}

impl std::fmt::Debug for SmartTurnDetector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmartTurnDetector")
            .field("threshold", &self.threshold)
            .field("window_samples", &self.window_samples)
            .field("min_audio_samples", &self.min_audio_samples)
            .field("fallback_timeout", &self.fallback_timeout)
            .finish_non_exhaustive()
    }
}

impl SmartTurnDetector {
    /// Build a detector backed by the shared [`SessionPool`] for
    /// `(model_path, pool_size, threads)`.
    pub(crate) fn with_pool_config(
        model_path: &Path,
        pool_size: usize,
        threads: usize,
        output: OutputKind,
        threshold: f32,
        window_secs: u32,
        min_audio_ms: u64,
        fallback_timeout_ms: u64,
    ) -> anyhow::Result<Self> {
        let pool = get_or_build_smart_pool(model_path, pool_size, threads, output)?;
        Ok(Self::with_model(
            Box::new(PooledOnnxModel(pool)),
            threshold,
            window_secs,
            min_audio_ms,
            fallback_timeout_ms,
        ))
    }

    /// A detector over `model`, which the tests stub.
    pub(crate) fn with_model(
        model: Box<dyn CompletionModel>,
        threshold: f32,
        window_secs: u32,
        min_audio_ms: u64,
        fallback_timeout_ms: u64,
    ) -> Self {
        let window_samples = (TARGET_SAMPLE_RATE as usize) * window_secs as usize;
        Self {
            model: Arc::new(Mutex::new(model)),
            ring: Arc::new(Mutex::new(Window {
                samples: VecDeque::with_capacity(window_samples),
                revision: 0,
            })),
            last_answer: Arc::new(Mutex::new(None)),
            threshold,
            window_samples,
            min_audio_samples: ((TARGET_SAMPLE_RATE as u64) * min_audio_ms / 1000) as usize,
            fallback_timeout: Duration::from_millis(fallback_timeout_ms),
            inference_in_flight: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Convert i16 PCM to normalised f32 and append to the rolling buffer.
    /// Resamples to 16 kHz when the input rate differs.
    fn push_samples(&self, samples: &[i16], sample_rate: u32) {
        if samples.is_empty() {
            return;
        }

        let f32_samples: Vec<f32> = samples
            .iter()
            .map(|&s| (s as f32) / (i16::MAX as f32))
            .collect();

        let resampled = if sample_rate == TARGET_SAMPLE_RATE {
            f32_samples
        } else {
            match voice_pipes_sdk::audio::resample::resample_f32(
                &f32_samples,
                sample_rate,
                TARGET_SAMPLE_RATE,
            ) {
                Ok(resampled) => resampled,
                // Audio at a rate nothing can convert carries no turn cue.
                Err(e) => {
                    tracing::debug!(error = %e, "smart-turn: chunk dropped");
                    return;
                }
            }
        };

        let mut ring = self.ring.lock();
        let cap = self.window_samples;
        ring.revision += 1;
        for s in resampled {
            if ring.samples.len() == cap {
                ring.samples.pop_front();
            }
            ring.samples.push_back(s);
        }
    }

    /// Samples held for the current turn.
    #[cfg(test)]
    pub(crate) fn buffered_samples(&self) -> usize {
        self.ring.lock().samples.len()
    }
}

/// The model's probability for a snapshot of the window, cut to at most
/// [`silence::MAX_TRAILING_SILENCE`] after the last speech. `None` when the
/// turn has less audio than the model needs: there is no probability to
/// report.
///
/// The model is asked once about each state of the window. `evaluate` runs
/// on every tick of the silence timer, and once the voice activity detector
/// has stopped forwarding audio the window no longer changes: the answer
/// would be the same, at the price of another inference.
fn run_inference(
    model: &Mutex<Box<dyn CompletionModel>>,
    ring: &Mutex<Window>,
    last_answer: &Mutex<Option<Answer>>,
    min_audio_samples: usize,
    pause: Duration,
) -> anyhow::Result<Option<f32>> {
    let (mut samples, revision): (Vec<f32>, u64) = {
        let ring = ring.lock();
        if ring.samples.len() < min_audio_samples {
            return Ok(None);
        }
        (ring.samples.iter().copied().collect(), ring.revision)
    };
    let shown =
        silence::len_with_trailing_silence_capped(&samples, pause, silence::MAX_TRAILING_SILENCE);
    samples.truncate(shown);
    if let Some(answer) = *last_answer.lock()
        && answer.revision == revision
        && answer.shown == shown
    {
        return Ok(Some(answer.probability));
    }
    // Only the model is locked while it runs; audio keeps arriving.
    let features = mel::log_mel_features(&samples);
    let probability = model.lock().probability(features)?;
    *last_answer.lock() = Some(Answer {
        revision,
        shown,
        probability,
    });
    Ok(Some(probability))
}

#[async_trait]
impl TurnDetector for SmartTurnDetector {
    async fn evaluate(
        &self,
        result: &TranscriptionResult,
        silence_duration: Duration,
    ) -> TurnSignal {
        // Hard fallback -- never let the model stall the pipeline forever.
        if silence_duration >= self.fallback_timeout {
            return TurnSignal::forced_complete();
        }

        let Some(_in_flight) = claim_inference(
            &result.text,
            silence_duration,
            MIN_SILENCE_FOR_INFERENCE,
            &self.inference_in_flight,
        ) else {
            // A skipped evaluation has no opinion on the probability. Saying
            // "incomplete with confidence 0" would read as the model having
            // ruled the turn out, which it has not: it never ran.
            return TurnSignal::incomplete();
        };

        // Move ONNX inference off the async runtime so we don't block other
        // tasks during the ~tens-of-ms CPU call.
        let model = Arc::clone(&self.model);
        let ring = Arc::clone(&self.ring);
        let last_answer = Arc::clone(&self.last_answer);
        let min_audio_samples = self.min_audio_samples;
        let probability = tokio::task::spawn_blocking(move || {
            run_inference(
                &model,
                &ring,
                &last_answer,
                min_audio_samples,
                silence_duration,
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("smart-turn join: {e}"))
        .and_then(|r| r);

        match probability {
            // Too little audio to ask the model: no opinion, as for a skip.
            Ok(None) => TurnSignal::incomplete(),
            Ok(Some(p)) if p >= self.threshold => {
                tracing::debug!(
                    probability = format!("{p:.3}"),
                    threshold = self.threshold,
                    "smart-turn: end-of-turn predicted"
                );
                TurnSignal::likely_complete().with_confidence(p)
            }
            Ok(Some(p)) => {
                tracing::trace!(
                    probability = format!("{p:.3}"),
                    threshold = self.threshold,
                    "smart-turn: not yet complete"
                );
                // Below the commit threshold the probability is still the
                // most informative thing in the pipeline about whether this
                // turn is ending, so it travels with the signal instead of
                // being collapsed into a bare "no".
                TurnSignal::incomplete().with_confidence(p)
            }
            Err(e) => {
                tracing::warn!(error = %e, "smart-turn inference failed; treating as incomplete");
                TurnSignal::incomplete()
            }
        }
    }

    fn feed_audio(&self, samples: &[i16], sample_rate: u32) {
        self.push_samples(samples, sample_rate);
    }

    /// The window holds one turn's audio: the next turn is judged on its
    /// own speech, not the tail of the last one.
    fn turn_ended(&self) {
        let mut ring = self.ring.lock();
        ring.samples.clear();
        ring.revision += 1;
    }

    fn name(&self) -> &'static str {
        "smart"
    }
}

// ── Factory ─────────────────────────────────────────────────

/// Factory for the Smart Turn v3 detector.
#[derive(Debug)]
pub(crate) struct SmartTurnFactory;

/// The settings Smart Turn reads from `[turn_detection]`.
const SMART_KEYS: &[&str] = &[
    "smart_model_path",
    "smart_output",
    "smart_threshold",
    "smart_window_secs",
    "smart_min_audio_ms",
    "smart_pool_size",
    "smart_threads",
];

/// Smart Turn's settings, parsed from the section's options.
#[derive(Debug)]
struct SmartSettings {
    model_path: String,
    output: OutputKind,
    threshold: f32,
    window_secs: u32,
    min_audio_ms: u64,
    pool_size: usize,
    threads: usize,
}

impl SmartSettings {
    /// Every problem with the settings, or the settings.
    fn parse(cfg: &TurnConfig) -> Result<Self, Vec<ConfigError>> {
        let mut errors = cfg.unknown_options(SMART_KEYS);
        let err =
            |key: &str, message: String| ConfigError::new(format!("turn_detection.{key}"), message);
        let model_path = match cfg.options.get("smart_model_path") {
            None => {
                errors.push(err(
                    "smart_model_path",
                    "required when turn_detection.mode = \"smart\"".into(),
                ));
                String::new()
            }
            Some(v) => match v.as_str() {
                Some(p) if Path::new(p).exists() => p.to_string(),
                Some(p) => {
                    errors.push(err("smart_model_path", format!("file not found: {p}")));
                    String::new()
                }
                None => {
                    errors.push(err("smart_model_path", "must be a path".into()));
                    String::new()
                }
            },
        };
        let mut o = cfg.options();
        let output = o.one_of("smart_output", OutputKind::NAMES, OutputKind::DEFAULT);
        let output = OutputKind::named(&output).unwrap_or(OutputKind::Probability);
        let threshold = o.f64_in("smart_threshold", 0.0..=1.0, f64::from(DEFAULT_THRESHOLD));
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a probability in [0, 1]; f32 is the model's precision"
        )]
        let threshold = threshold as f32;
        let window_secs = o.u64_in(
            "smart_window_secs",
            WINDOW_SECS,
            u64::from(DEFAULT_WINDOW_SECS),
        );
        let window_secs = u32::try_from(window_secs).unwrap_or(DEFAULT_WINDOW_SECS);
        let min_audio_ms = o.u64_in("smart_min_audio_ms", MIN_AUDIO_MS, DEFAULT_MIN_AUDIO_MS);
        let pool_size = o.usize_in("smart_pool_size", POOL_SIZE_RANGE, DEFAULT_POOL_SIZE);
        let default_threads = voice_pipes_onnx::intra_threads_from_env(DEFAULT_THREADS);
        let threads = o.usize_in("smart_threads", THREADS_RANGE, default_threads);
        errors.extend(o.into_value_errors());
        if errors.is_empty() {
            Ok(Self {
                model_path,
                output,
                threshold,
                window_secs,
                min_audio_ms,
                pool_size,
                threads,
            })
        } else {
            Err(errors)
        }
    }
}

impl TurnDetectorFactory for SmartTurnFactory {
    fn name(&self) -> &'static str {
        "smart"
    }

    fn validate(&self, cfg: &TurnConfig) -> Vec<ConfigError> {
        SmartSettings::parse(cfg).err().unwrap_or_default()
    }

    fn build(
        &self,
        cfg: &TurnConfig,
        _ctx: &voice_pipes_sdk::BuildContext<'_>,
    ) -> Result<Box<dyn TurnDetector>, voice_pipes_sdk::BuildError> {
        voice_pipes_sdk::options::validated(self.validate(cfg))?;
        let s = SmartSettings::parse(cfg).map_err(|errors| {
            let messages: Vec<String> = errors
                .iter()
                .map(|e| format!("{}: {}", e.field, e.message))
                .collect();
            anyhow::anyhow!("{}", messages.join("; "))
        })?;
        let detector = SmartTurnDetector::with_pool_config(
            Path::new(&s.model_path),
            s.pool_size,
            s.threads,
            s.output,
            s.threshold,
            s.window_secs,
            s.min_audio_ms,
            cfg.silence_timeout_ms,
        )?;
        tracing::info!(
            model = s.model_path,
            pool_size = s.pool_size,
            threads = s.threads,
            output_kind = s.output.name(),
            threshold = s.threshold,
            window_secs = s.window_secs,
            min_audio_ms = s.min_audio_ms,
            fallback_timeout_ms = cfg.silence_timeout_ms,
            "smart-turn detector ready"
        );
        Ok(Box::new(detector))
    }

    fn param_schema(&self) -> Vec<voice_pipes_sdk::schema::ParamDescriptor> {
        use voice_pipes_sdk::schema::ParamDescriptor;
        vec![
            ParamDescriptor::static_path(
                "smart_model_path",
                "Smart model path",
                "Path to the Smart Turn ONNX model file. Runs on the CPU whatever VP_ORT_EP says.",
            ),
            ParamDescriptor::static_enum(
                "smart_output",
                "Smart model output",
                "What the model's output holds: 'probability' (one value, sigmoid inside the model; \
                 Smart Turn v3 exports, the default), 'logit' (one value, sigmoid applied by the \
                 plugin) or 'class_logits' ([incomplete, complete], softmax applied by the plugin). \
                 An output that does not fit is refused at startup.",
                OutputKind::NAMES,
            ),
            // Read once when the detector is built: shown, changed by a restart.
            ParamDescriptor::mutable_float(
                "smart_threshold",
                "Smart threshold",
                "Probability threshold above which the turn is considered complete (range 0.0-1.0, default 0.5).",
                0.0,
                1.0,
            )
            .restart_required(),
            ParamDescriptor::mutable_int(
                "smart_window_secs",
                "Smart window (s)",
                "Rolling audio window duration in seconds (default 8).",
                bound(*WINDOW_SECS.start()),
                bound(*WINDOW_SECS.end()),
            )
            .restart_required(),
            ParamDescriptor::mutable_int(
                "smart_min_audio_ms",
                "Smart min audio (ms)",
                "Minimum audio duration buffered before running ONNX evaluation (default 500 ms).",
                bound(*MIN_AUDIO_MS.start()),
                bound(*MIN_AUDIO_MS.end()),
            )
            .restart_required(),
            ParamDescriptor::mutable_int(
                "smart_pool_size",
                "Smart pool size",
                "Shared ONNX session pool size across concurrent WebSocket sessions (default 2).",
                bound(*POOL_SIZE_RANGE.start() as u64),
                bound(*POOL_SIZE_RANGE.end() as u64),
            )
            .restart_required(),
            ParamDescriptor::mutable_int(
                "smart_threads",
                "Smart threads",
                "Intra-op threads per Smart Turn ONNX session (default 2, or VP_ORT_THREADS).",
                bound(*THREADS_RANGE.start() as u64),
                bound(*THREADS_RANGE.end() as u64),
            )
            .restart_required(),
        ]
    }
}

/// A range bound as the schema's integer type; the bounds are small.
fn bound(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[cfg(test)]
#[path = "tests/turn_smart.rs"]
mod tests;
