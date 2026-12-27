use std::os::unix::net::UnixStream;
use std::sync::Arc;

use remowt_link_shared::generated::remowt::prompt::{Cancelled, InputFailed};
use tokio::sync::{Mutex, oneshot};

use crate::dialog::{Answer, Dialog, Question, too_long};
use crate::{Error, Prompt, Prompter, Result};

#[derive(Clone, Default)]
pub struct DesktopPrompter {
	one_at_a_time: Arc<Mutex<()>>,
}

fn failed(message: impl ToString) -> Error {
	Error::InputFailed(InputFailed {
		message: message.to_string(),
	})
}

impl DesktopPrompter {
	async fn ask(&self, prompt: &Prompt, question: Question) -> Result<Answer> {
		if let Some(reason) = too_long(prompt, &question) {
			return Err(failed(reason));
		}
		let _guard = self.one_at_a_time.lock().await;
		let title = prompt.title.clone();
		let (answer, answered) = oneshot::channel();
		let animated = matches!(question, Question::Text { .. });
		let mut dialog = Dialog::new(prompt, question, answer);
		let (_cancel, cancelled) = UnixStream::pair().map_err(failed)?;
		let (ended, end) = oneshot::channel();
		std::thread::Builder::new()
			.name("remowt-prompt".to_owned())
			.spawn(move || {
				dialog.still = !animated || crate::motion::is_reduced();
				let result = remowt_ui::show_prompt(Box::new(dialog), &title, cancelled.into());
				let _ = ended.send(result);
			})
			.map_err(failed)?;
		end.await
			.map_err(|_| failed("the prompt thread is gone"))?
			.map_err(failed)?;
		answered.await.map_err(|_| Error::Cancelled(Cancelled {}))
	}
}

impl Prompter for DesktopPrompter {
	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> Result<u32> {
		let variants = variants.iter().map(|v| (*v).to_owned()).collect();
		match self.ask(prompt, Question::Choice(variants)).await? {
			Answer::Chosen(index) => Ok(index),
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
