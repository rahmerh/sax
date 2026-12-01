use std::path::PathBuf;

use dialoguer::Input;
use thiserror::Error;

use crate::theme;

#[derive(Debug, Error)]
#[error("could not ask '{question}': {source}; pass the path as an argument instead")]
pub struct PromptError {
    question: String,
    #[source]
    source: dialoguer::Error,
}

#[cfg_attr(test, mockall::automock)]
pub trait Prompt {
    fn path(&self, message: &str) -> Result<PathBuf, PromptError>;
}

pub struct Prompter;

impl Prompt for Prompter {
    fn path(&self, message: &str) -> Result<PathBuf, PromptError> {
        let theme = theme::default_theme();

        let input: String = Input::with_theme(&theme)
            .with_prompt(message)
            .interact_text()
            .map_err(|source| PromptError {
                question: message.to_string(),
                source,
            })?;

        Ok(PathBuf::from(input))
    }
}

#[cfg(test)]
impl PromptError {
    pub fn not_a_terminal(question: &str) -> Self {
        Self {
            question: question.to_string(),
            source: dialoguer::Error::IO(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "not a terminal",
            )),
        }
    }
}
