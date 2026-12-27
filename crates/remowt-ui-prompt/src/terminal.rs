use goodlog_prompt::{Answer, Error as TerminalError, Question, ask};
use remowt_link_shared::generated::remowt::prompt::Cancelled;

use crate::{Error, Prompt, Prompter, Result, failed};

/// Asks in the terminal of the process, below the logs and progress bars that go through goodlog.
///
/// It reads the terminal's keys, so the process must not read them itself meanwhile.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct TerminalPrompter {}

impl TerminalPrompter {
	async fn ask(&self, prompt: &Prompt, question: Question) -> Result<Answer> {
		let prompt = goodlog_prompt::Prompt {
			source: prompt.source.iter().map(|s| s.0.to_string()).collect(),
			title: prompt.title.clone(),
			message: prompt.message.clone(),
			details: prompt
				.details
				.iter()
				.map(|d| (d.label.clone(), d.value.clone()))
				.collect(),
		};
		ask(&prompt, question).await.map_err(|e| match e {
			TerminalError::Cancelled => Error::Cancelled(Cancelled {}),
			e @ TerminalError::Terminal(_) => failed(e),
		})
	}
}

impl Prompter for TerminalPrompter {
	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> Result<u32> {
		let variants = variants.iter().map(|v| (*v).to_owned()).collect();
		match self.ask(prompt, Question::Choice(variants)).await? {
			Answer::Chosen(index) => u32::try_from(index).map_err(failed),
			_ => Err(failed("unexpected answer")),
		}
	}

	async fn prompt_text(&self, prompt: &Prompt, echo: bool) -> Result<String> {
		match self.ask(prompt, Question::Text { echo }).await? {
			Answer::Entered(text) => Ok(text),
			_ => Err(failed("unexpected answer")),
		}
	}

	async fn display_text(&self, prompt: &Prompt, error: bool) -> Result<()> {
		self.ask(prompt, Question::Message { error })
			.await
			.map(|_| ())
	}
}
