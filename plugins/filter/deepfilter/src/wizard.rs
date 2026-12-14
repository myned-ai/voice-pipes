//! What the ERB Wiener noise filter gives the setup wizard.

use voice_pipes_sdk::{WizardChoice, WizardDeploy};

/// The audio filter settings the wizard writes when the noise filter is
/// selected. It has no model file: the filter is classical DSP.
pub fn wizard_choices() -> Vec<WizardChoice> {
    vec![WizardChoice::new(
        "ERB Wiener noise filter (offline, classical DSP, no model)",
        WizardDeploy::Registry {
            key: "deepfilter".into(),
        },
    )]
}
