use std::cell::RefCell;
use std::collections::VecDeque;

use anyhow::Result;

use super::Prompt;

/// One scripted answer. `Default` accepts whatever default the wizard
/// offers for that question (works for `select`, `text` and `confirm`).
#[derive(Debug, Clone)]
#[allow(
    dead_code,
    reason = "general-purpose test fixture; not every variant is scripted yet"
)]
pub enum Answer {
    Default,
    Select(usize),
    Text(String),
    Password(String),
    Confirm(bool),
}

#[derive(Debug)]
pub struct ScriptedPrompt {
    answers: RefCell<VecDeque<Answer>>,
}

impl ScriptedPrompt {
    pub fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
        Self {
            answers: RefCell::new(answers.into_iter().collect()),
        }
    }

    fn next(&self, prompt: &str) -> Answer {
        self.answers
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| panic!("no scripted answer left for prompt: {prompt}"))
    }

    /// Asserts the wizard consumed every scripted answer.
    pub fn assert_exhausted(&self) {
        let left = self.answers.borrow();
        assert!(
            left.is_empty(),
            "unconsumed scripted answers: {:?}",
            left.iter().collect::<Vec<_>>()
        );
    }
}

impl Prompt for ScriptedPrompt {
    fn select(&self, prompt: &str, items: &[&str], default: usize) -> Result<usize> {
        match self.next(prompt) {
            Answer::Default => Ok(default),
            Answer::Select(idx) => {
                assert!(
                    idx < items.len(),
                    "select index {idx} out of range for: {prompt}"
                );
                Ok(idx)
            }
            other => panic!("expected Select/Default for {prompt:?}, got {other:?}"),
        }
    }

    fn text(&self, prompt: &str, default: &str) -> Result<String> {
        match self.next(prompt) {
            Answer::Default => Ok(default.to_string()),
            Answer::Text(t) => Ok(t),
            other => panic!("expected Text/Default for {prompt:?}, got {other:?}"),
        }
    }

    fn password(&self, prompt: &str) -> Result<String> {
        match self.next(prompt) {
            Answer::Password(p) => Ok(p),
            other => panic!("expected Password for {prompt:?}, got {other:?}"),
        }
    }

    fn confirm(&self, prompt: &str, default: bool) -> Result<bool> {
        match self.next(prompt) {
            Answer::Default => Ok(default),
            Answer::Confirm(b) => Ok(b),
            other => panic!("expected Confirm/Default for {prompt:?}, got {other:?}"),
        }
    }
}
