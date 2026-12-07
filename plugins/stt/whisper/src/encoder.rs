//! Whisper encoder -- ONNX runtime session wrapping `encoder_model.onnx`.

use std::path::Path;

use ort::session::Session;
use ort::value::Tensor;
use voice_pipes_sdk::SttError;

use crate::mel::N_FRAMES;

/// ONNX-backed encoder wrapper for `OpenAI` Whisper STT.
#[derive(Debug)]
pub(crate) struct WhisperEncoder {
    session: Session,
    input_name: String,
    n_mels: usize,
}

impl WhisperEncoder {
    /// Load the encoder session from `model_path` and infer its mel bin count
    /// (80 for Whisper v1/v2, 128 for Whisper v3 / turbo).
    pub(crate) fn new(
        model_path: &Path,
        threads: usize,
        fallback_n_mels: usize,
    ) -> Result<Self, SttError> {
        let session = crate::open_session(model_path, threads, "encoder")?;

        let (input_name, n_mels) = inspect_encoder_input(&session, fallback_n_mels);
        tracing::info!(
            model = %model_path.display(),
            tensor_name = %input_name,
            n_mels,
            "Whisper encoder loaded"
        );

        Ok(Self {
            session,
            input_name,
            n_mels,
        })
    }

    /// Number of mel bins the encoder expects (`80` or `128`).
    pub(crate) fn n_mels(&self) -> usize {
        self.n_mels
    }

    /// Run a `[1, n_mels, 3000]` log-Mel spectrogram through the Whisper encoder.
    pub(crate) fn encode(&mut self, mel_features: &[f32]) -> Result<EncoderOutput, SttError> {
        let expected = self.n_mels * N_FRAMES;
        if mel_features.len() != expected {
            return Err(SttError::InvalidAudio(format!(
                "Whisper encoder expected {expected} mel floats ([1, {}, {N_FRAMES}]), got {}",
                self.n_mels,
                mel_features.len()
            )));
        }

        let input_tensor =
            Tensor::from_array(([1usize, self.n_mels, N_FRAMES], mel_features.to_vec())).map_err(
                |e| {
                    SttError::InferenceFailed(format!("Whisper encoder input_features tensor: {e}"))
                },
            )?;

        let outputs = self
            .session
            .run(ort::inputs![
                self.input_name.as_str() => input_tensor,
            ])
            .map_err(|e| SttError::InferenceFailed(format!("Whisper encoder run: {e}")))?;

        let hidden = outputs.values().next().ok_or_else(|| {
            SttError::InferenceFailed("Whisper encoder returned no output".into())
        })?;
        let (shape, data) = hidden.try_extract_tensor::<f32>().map_err(|e| {
            SttError::InferenceFailed(format!("Whisper encoder extract hidden states: {e}"))
        })?;

        Ok(EncoderOutput {
            hidden_states: data.to_vec(),
            shape: shape.to_vec(),
        })
    }
}

/// Read the encoder's input tensor name (`input_features`) and static mel dim if present.
fn inspect_encoder_input(session: &Session, fallback_n_mels: usize) -> (String, usize) {
    let Some(first) = session.inputs().first() else {
        return ("input_features".into(), fallback_n_mels);
    };
    let name = first.name().to_string();
    let n_mels = if let ort::value::ValueType::Tensor { shape, .. } = first.dtype()
        && let Some(&dim) = shape.get(1)
        && let Ok(m) = usize::try_from(dim)
        && (m == 80 || m == 128)
    {
        m
    } else {
        fallback_n_mels
    };
    (name, n_mels)
}

/// Extracted encoder hidden states (`[1, 1500, d_model]`).
#[derive(Debug, Clone)]
pub(crate) struct EncoderOutput {
    pub(crate) hidden_states: Vec<f32>,
    pub(crate) shape: Vec<i64>,
}
