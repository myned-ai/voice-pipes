//! How Whisper offers itself in the setup wizard.

use voice_pipes_sdk::{WizardChoice, WizardDeploy, WizardField};

/// The Cargo feature the worker image needs for this recogniser.
const FEATURE: &str = "stt-whisper";

/// Whisper's wizard entry (batch / high-accuracy multilingual ONNX recogniser).
pub fn wizard_choices() -> Vec<WizardChoice> {
    vec![
        WizardChoice::new(
            "Whisper (Local ONNX, Batch / Benchmark)",
            WizardDeploy::Registry {
                key: "whisper".into(),
            },
        )
        .with_feature(Some(FEATURE.into()))
        .with_fields(vec![WizardField::path(
            "model_dir",
            "Whisper ONNX model directory path",
            "models/whisper",
        )])
        .with_menu_rank(5),
    ]
}
