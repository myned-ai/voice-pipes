//! Whisper decoder -- ONNX runtime session wrapping `decoder_model_merged.onnx`
//! (with KV-cache) or `decoder_model.onnx` (full-prefix fallback) plus token
//! decoding via the `tokenizers` crate.

use std::borrow::Cow;
use std::path::Path;

use ort::session::{Session, SessionInputValue, SessionOutputs};
use ort::value::{DynValue, Tensor, TensorRef};
use tokenizers::Tokenizer;
use voice_pipes_sdk::SttError;

use crate::encoder::EncoderOutput;

/// One KV-cache input slot of a merged Optimum Whisper decoder and its matching output.
#[derive(Debug)]
struct CacheSlot {
    /// `past_key_values.{layer}.{decoder|encoder}.{key|value}`.
    past: String,
    /// `present.{layer}.{decoder|encoder}.{key|value}`.
    present: String,
    /// Cross-attention cache: produced on step 0 and reused unchanged afterward.
    cross: bool,
}

/// How the decoder ONNX session is driven.
#[derive(Debug)]
enum DecodeMode {
    /// `decoder_model.onnx`: re-runs the full token prefix each step.
    FullPrefix,
    /// `decoder_model_merged.onnx`: feeds prompt on step 0, then 1 token/step with KV-cache.
    Cached {
        slots: Vec<CacheSlot>,
        heads: usize,
        head_dim: usize,
    },
}

/// Resolved Whisper special token IDs from `tokenizer.json`.
#[derive(Debug, Clone)]
pub(crate) struct WhisperSpecialTokens {
    pub(crate) sot: i64,
    pub(crate) eot: i64,
    pub(crate) prompt_ids: Vec<i64>,
    pub(crate) timestamp_begin: Option<usize>,
}

impl WhisperSpecialTokens {
    /// Resolve special tokens dynamically from `tokenizer.json` so both
    /// Whisper v1/v2 (vocab 51865), v3/turbo (vocab 51866), and `.en` models work.
    pub(crate) fn from_tokenizer(
        tokenizer: &Tokenizer,
        language: &str,
        task: &str,
    ) -> Result<Self, SttError> {
        let sot = lookup_token(tokenizer, "<|startoftranscript|>")?;
        let eot = lookup_token(tokenizer, "<|endoftext|>")?;

        let mut prompt_ids = vec![sot];
        // Multilingual models include `<|en|>` / `<|de|>` / etc. and `<|transcribe|>` / `<|translate|>`.
        // English-only `.en` models omit the language/task tokens.
        let lang_tok = format!("<|{language}|>");
        if let Some(lang_id) = tokenizer.token_to_id(&lang_tok) {
            prompt_ids.push(i64::from(lang_id));
        }
        let task_tok = format!("<|{task}|>");
        if let Some(task_id) = tokenizer.token_to_id(&task_tok) {
            prompt_ids.push(i64::from(task_id));
        }
        if let Some(no_ts_id) = tokenizer.token_to_id("<|notimestamps|>") {
            prompt_ids.push(i64::from(no_ts_id));
        }

        let timestamp_begin = tokenizer
            .token_to_id("<|0.00|>")
            .and_then(|id| usize::try_from(id).ok());

        Ok(Self {
            sot,
            eot,
            prompt_ids,
            timestamp_begin,
        })
    }
}

fn lookup_token(tokenizer: &Tokenizer, name: &str) -> Result<i64, SttError> {
    tokenizer
        .token_to_id(name)
        .map(i64::from)
        .ok_or_else(|| SttError::ModelLoadFailed(format!("Whisper tokenizer missing token {name}")))
}

/// ONNX-backed Whisper decoder wrapper.
#[derive(Debug)]
pub(crate) struct WhisperDecoder {
    session: Session,
    tokenizer: Tokenizer,
    mode: DecodeMode,
    special: WhisperSpecialTokens,
}

/// Inspect a decoder session's inputs to detect merged KV-cache mode vs full-prefix mode.
fn decode_mode(session: &Session) -> Result<DecodeMode, SttError> {
    if !session
        .inputs()
        .iter()
        .any(|i| i.name() == "use_cache_branch")
    {
        return Ok(DecodeMode::FullPrefix);
    }

    let mut slots = Vec::new();
    let mut dims: Option<(usize, usize)> = None;
    for input in session.inputs() {
        let name = input.name();
        if !name.starts_with("past_key_values.") {
            continue;
        }
        if let ort::value::ValueType::Tensor { shape, .. } = input.dtype()
            && let (Some(&h), Some(&d)) = (shape.get(1), shape.get(3))
            && let (Ok(h), Ok(d)) = (usize::try_from(h), usize::try_from(d))
            && h > 0
            && d > 0
        {
            dims.get_or_insert((h, d));
        }
        slots.push(CacheSlot {
            past: name.to_string(),
            present: name.replacen("past_key_values", "present", 1),
            cross: name.contains(".encoder."),
        });
    }

    let (heads, head_dim) = dims.ok_or_else(|| {
        SttError::ModelLoadFailed("Whisper merged decoder: no cache input shape".into())
    })?;
    if slots.is_empty() {
        return Err(SttError::ModelLoadFailed(
            "Whisper merged decoder: no past_key_values inputs".into(),
        ));
    }

    Ok(DecodeMode::Cached {
        slots,
        heads,
        head_dim,
    })
}

/// Argmax over the last position of `[1, seq, vocab]`, optionally suppressing
/// timestamp tokens (`>= timestamp_begin`).
fn argmax_last(
    shape: &[i64],
    logits: &[f32],
    timestamp_begin: Option<usize>,
) -> Result<i64, SttError> {
    let vocab_size = shape
        .get(2)
        .and_then(|&v| usize::try_from(v).ok())
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            SttError::InferenceFailed(format!("Whisper decoder logits shape {shape:?}"))
        })?;
    let seq = shape
        .get(1)
        .and_then(|&s| usize::try_from(s).ok())
        .unwrap_or(0);
    let last = logits
        .get(seq.saturating_sub(1) * vocab_size..seq * vocab_size)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| {
            SttError::InferenceFailed("Whisper decoder logits shorter than shape".into())
        })?;

    // Limit candidate range to exclude timestamp tokens when `<|notimestamps|>` is active.
    let search_slice = match timestamp_begin {
        Some(ts_start) if ts_start > 0 && ts_start <= last.len() => {
            last.get(..ts_start).unwrap_or(last)
        }
        _ => last,
    };

    let token = voice_pipes_onnx::argmax(search_slice).ok_or_else(|| {
        SttError::InferenceFailed("Whisper decoder logits hold no usable value".into())
    })?;
    i64::try_from(token)
        .map_err(|e| SttError::InferenceFailed(format!("Whisper decoder vocabulary: {e}")))
}

fn logits<'s>(outputs: &'s SessionOutputs<'_>) -> Result<(&'s [i64], &'s [f32]), SttError> {
    let value = outputs
        .get("logits")
        .ok_or_else(|| SttError::InferenceFailed("Whisper decoder returned no logits".into()))?;
    let (shape, data) = value
        .try_extract_tensor::<f32>()
        .map_err(|e| SttError::InferenceFailed(format!("Whisper decoder extract logits: {e}")))?;
    Ok((shape, data))
}

fn to_token_u32(id: i64) -> Result<u32, SttError> {
    u32::try_from(id).map_err(|e| {
        SttError::InferenceFailed(format!("Whisper decoder token {id} out of range: {e}"))
    })
}

impl WhisperDecoder {
    /// Load the decoder session and tokenizer from `model_path` and `tokenizer_path`.
    pub(crate) fn new(
        model_path: &Path,
        tokenizer_path: &Path,
        threads: usize,
        language: &str,
        task: &str,
    ) -> Result<Self, SttError> {
        let session = crate::open_session(model_path, threads, "decoder")?;
        let tokenizer = Tokenizer::from_file(tokenizer_path).map_err(|e| {
            SttError::ModelLoadFailed(format!(
                "failed to load Whisper tokenizer from {}: {e}",
                tokenizer_path.display()
            ))
        })?;
        let special = WhisperSpecialTokens::from_tokenizer(&tokenizer, language, task)?;
        let mode = decode_mode(&session)?;

        tracing::info!(
            model = %model_path.display(),
            cached = matches!(mode, DecodeMode::Cached { .. }),
            prompt_len = special.prompt_ids.len(),
            language,
            task,
            "Whisper decoder loaded"
        );

        Ok(Self {
            session,
            tokenizer,
            mode,
            special,
        })
    }

    pub(crate) fn is_cached(&self) -> bool {
        matches!(self.mode, DecodeMode::Cached { .. })
    }

    /// Infer Whisper mel bin count from tokenizer vocabulary size:
    /// Whisper v3 / `large-v3-turbo` uses 51,866 tokens (128 mel bins),
    /// whereas v1/v2 (`tiny`/`base`/`small`/`medium`/`large-v2`) uses <= 51,865 (80 mel bins).
    pub(crate) fn inferred_n_mels(&self) -> usize {
        if self.tokenizer.get_vocab_size(true) >= 51_866 {
            128
        } else {
            80
        }
    }

    /// Autoregressively decode token IDs given encoder hidden states.
    pub(crate) fn decode(
        &mut self,
        encoder_out: &EncoderOutput,
        max_new_tokens: usize,
    ) -> Result<Vec<u32>, SttError> {
        if self.is_cached() {
            self.decode_cached(encoder_out, max_new_tokens, true)
        } else {
            self.decode_full_prefix(encoder_out, max_new_tokens)
        }
    }

    /// Run a couple of decode steps during warm-up so both uncached and cached
    /// branches pay their first-run compilation cost before live traffic.
    pub(crate) fn warm_up(&mut self, encoder_out: &EncoderOutput) -> Result<(), SttError> {
        if self.is_cached() {
            self.decode_cached(encoder_out, 2, false).map(|_| ())
        } else {
            self.decode_full_prefix(encoder_out, 1).map(|_| ())
        }
    }

    fn decode_cached(
        &mut self,
        encoder_out: &EncoderOutput,
        max_new_tokens: usize,
        stop_at_eos: bool,
    ) -> Result<Vec<u32>, SttError> {
        let DecodeMode::Cached {
            slots,
            heads,
            head_dim,
        } = &self.mode
        else {
            return Err(SttError::InferenceFailed(
                "Whisper decoder: full-prefix export has no cache".into(),
            ));
        };
        let err = |what: &str| {
            let what = what.to_string();
            move |e: ort::Error| SttError::InferenceFailed(format!("Whisper decoder {what}: {e}"))
        };

        let allocator = ort::memory::Allocator::default();
        let mut past: Vec<DynValue> = Vec::with_capacity(slots.len());
        for _ in slots {
            let empty = Tensor::<f32>::new(&allocator, [1usize, *heads, 0, *head_dim])
                .map_err(err("empty cache tensor"))?;
            past.push(empty.into_dyn());
        }

        let mut tokens: Vec<u32> = Vec::new();
        let mut step_ids: Vec<i64> = self.special.prompt_ids.clone();
        let mut use_cache = false;

        for _ in 0..max_new_tokens {
            let hidden = TensorRef::from_array_view((
                encoder_out.shape.as_slice(),
                encoder_out.hidden_states.as_slice(),
            ))
            .map_err(err("encoder_hidden_states tensor"))?;
            let ids = Tensor::from_array(([1usize, step_ids.len()], step_ids.clone()))
                .map_err(err("input_ids tensor"))?;
            let branch = Tensor::from_array(([1usize], vec![use_cache]))
                .map_err(err("use_cache_branch tensor"))?;

            let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
                Vec::with_capacity(slots.len() + 3);
            inputs.push(("input_ids".into(), ids.into()));
            inputs.push(("encoder_hidden_states".into(), hidden.into()));
            inputs.push(("use_cache_branch".into(), branch.into()));
            for (slot, value) in slots.iter().zip(&past) {
                inputs.push((slot.past.as_str().into(), value.view().into()));
            }

            let mut outputs = self.session.run(inputs).map_err(err("run"))?;
            let next = {
                let (shape, logits_data) = logits(&outputs)?;
                argmax_last(shape, logits_data, self.special.timestamp_begin)?
            };

            for (slot, value) in slots.iter().zip(past.iter_mut()) {
                if slot.cross && use_cache {
                    continue;
                }
                *value = outputs.remove(slot.present.as_str()).ok_or_else(|| {
                    SttError::InferenceFailed(format!(
                        "Whisper decoder output {} missing",
                        slot.present
                    ))
                })?;
            }
            use_cache = true;

            if next == self.special.eot && stop_at_eos {
                break;
            }
            if next != self.special.sot {
                tokens.push(to_token_u32(next)?);
            }
            step_ids = vec![next];
        }

        Ok(tokens)
    }

    fn decode_full_prefix(
        &mut self,
        encoder_out: &EncoderOutput,
        max_new_tokens: usize,
    ) -> Result<Vec<u32>, SttError> {
        let mut tokens = self.special.prompt_ids.clone();
        let prompt_len = tokens.len();

        let enc_hidden_states = Tensor::from_array((
            encoder_out.shape.as_slice(),
            encoder_out.hidden_states.clone(),
        ))
        .map_err(|e| {
            SttError::InferenceFailed(format!(
                "Whisper decoder encoder_hidden_states tensor: {e}"
            ))
        })?;

        for _ in 0..max_new_tokens {
            let seq_len = tokens.len();
            let input_ids_tensor =
                Tensor::from_array(([1usize, seq_len], tokens.clone())).map_err(|e| {
                    SttError::InferenceFailed(format!("Whisper decoder input_ids tensor: {e}"))
                })?;

            let outputs = self
                .session
                .run(ort::inputs![
                    "input_ids" => input_ids_tensor,
                    "encoder_hidden_states" => enc_hidden_states.clone(),
                ])
                .map_err(|e| SttError::InferenceFailed(format!("Whisper decoder run: {e}")))?;

            let (shape, logits_data) = logits(&outputs)?;
            let next_token = argmax_last(shape, logits_data, self.special.timestamp_begin)?;
            if next_token == self.special.eot {
                break;
            }
            tokens.push(next_token);
        }

        tokens
            .iter()
            .skip(prompt_len)
            .map(|&t| to_token_u32(t))
            .collect()
    }

    /// Detokenize generated token IDs into trimmed UTF-8 text.
    pub(crate) fn detokenize(&self, tokens: &[u32]) -> Result<String, SttError> {
        let text = self
            .tokenizer
            .decode(tokens, true)
            .map_err(|e| SttError::InferenceFailed(format!("Whisper detokenize failed: {e}")))?;
        Ok(text.trim().to_string())
    }
}
