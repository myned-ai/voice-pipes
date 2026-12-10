//! TTY prompting abstraction.
//!
//! The wizard never talks to `dialoguer` directly — it goes through [`Prompt`]
//! so tests can script answers ([`ScriptedPrompt`]) and run without a TTY.

use anyhow::Result;
use dialoguer::{Confirm, Input, Password, Select, theme::ColorfulTheme};

/// Interactive questions the wizard can ask.
pub(super) trait Prompt {
    /// Menu selection; returns the chosen item index.
    fn select(&self, prompt: &str, items: &[&str], default: usize) -> Result<usize>;

    /// Free-text input with a default value.
    fn text(&self, prompt: &str, default: &str) -> Result<String>;

    /// Hidden input for secrets (keys must not echo to the terminal
    /// or land in shell/session history). Empty input is allowed.
    fn password(&self, prompt: &str) -> Result<String>;

    /// Yes/no confirmation.
    fn confirm(&self, prompt: &str, default: bool) -> Result<bool>;
}

/// Production implementation backed by `dialoguer`.
#[derive(Debug, Default)]
pub(super) struct DialoguerPrompt;

impl Prompt for DialoguerPrompt {
    fn select(&self, prompt: &str, items: &[&str], default: usize) -> Result<usize> {
        Ok(Select::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt)
            .default(default)
            .items(items)
            .interact()?)
    }

    fn text(&self, prompt: &str, default: &str) -> Result<String> {
        Ok(Input::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt)
            .default(default.to_string())
            .interact_text()?)
    }

    fn password(&self, prompt: &str) -> Result<String> {
        Ok(Password::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt)
            .allow_empty_password(true)
            .interact()?)
    }

    fn confirm(&self, prompt: &str, default: bool) -> Result<bool> {
        Ok(Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt)
            .default(default)
            .interact()?)
    }
}

/// Test implementation replaying a scripted queue of answers.
///
/// Panics (with the prompt text) when an answer is missing or of the wrong
/// kind, so a drifted script fails loudly at the exact question.
#[cfg(test)]
#[path = "tests/prompt_scripted.rs"]
pub mod scripted;
