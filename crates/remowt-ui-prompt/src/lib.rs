#[cfg(unix)]
use std::fmt::Display;
use std::future::Future;
use std::result;

#[cfg(unix)]
pub mod askpass;
#[cfg(unix)]
pub mod auto;
pub mod bifrost;
#[cfg(unix)]
pub mod desktop;
#[cfg(unix)]
mod dialog;
#[cfg(unix)]
mod motion;
#[cfg(unix)]
pub mod terminal;

pub use remowt_link_shared::Source;
#[cfg(unix)]
use remowt_link_shared::generated::remowt::prompt::InputFailed;
pub use remowt_link_shared::generated::remowt::prompt::service::Error;
pub use remowt_link_shared::prompt::{Detail, Prompt};

pub type Result<T, E = Error> = result::Result<T, E>;

#[cfg(unix)]
fn failed(message: impl Display) -> Error {
	Error::InputFailed(InputFailed {
		message: format!("{message:#}"),
	})
}

pub trait Prompter: Send + Sync {
	fn prompt_radio(&self, prompt: &Prompt) -> impl Future<Output = Result<bool>> + Send {
		let fut = self.prompt_enum(prompt, &["No", "Yes"]);
		async { fut.await.map(|v| v == 1) }
	}
	fn prompt_enum(
		&self,
		prompt: &Prompt,
		variants: &[&str],
	) -> impl Future<Output = Result<u32>> + Send;
	fn prompt_text(
		&self,
		prompt: &Prompt,
		echo: bool,
	) -> impl Future<Output = Result<String>> + Send;
	fn display_text(&self, prompt: &Prompt, error: bool)
	-> impl Future<Output = Result<()>> + Send;
}
impl<P> Prompter for &P
where
	P: Prompter,
{
	fn prompt_radio(&self, prompt: &Prompt) -> impl Future<Output = Result<bool>> + Send {
		(*self).prompt_radio(prompt)
	}

	fn prompt_enum(
		&self,
		prompt: &Prompt,
		variants: &[&str],
	) -> impl Future<Output = Result<u32>> + Send {
		(*self).prompt_enum(prompt, variants)
	}

	fn prompt_text(
		&self,
		prompt: &Prompt,
		echo: bool,
	) -> impl Future<Output = Result<String>> + Send {
		(*self).prompt_text(prompt, echo)
	}

	fn display_text(
		&self,
		prompt: &Prompt,
		error: bool,
	) -> impl Future<Output = Result<()>> + Send {
		(*self).display_text(prompt, error)
	}
}

#[derive(Clone)]
pub struct PrependSourcePrompter<P> {
	pub prompter: P,
	pub source: Vec<Source>,
	pub message: String,
	pub details: Vec<Detail>,
	pub request: Option<String>,
}
impl<P> PrependSourcePrompter<P> {
	fn extend(&self, input: &Prompt) -> Prompt {
		let mut out = input.clone();
		out.source.splice(0..0, self.source.iter().cloned());
		if !self.message.is_empty() {
			if !out.message.is_empty() {
				out.message.push_str("\n\n");
			}
			out.message.push_str(&self.message);
		}
		out.details.extend(self.details.iter().cloned());
		if self.request.is_some() {
			out.request.clone_from(&self.request);
		}
		out
	}
}
impl<P> Prompter for PrependSourcePrompter<P>
where
	P: Prompter + Sync,
{
	async fn prompt_radio(&self, prompt: &Prompt) -> Result<bool> {
		self.prompter.prompt_radio(&self.extend(prompt)).await
	}

	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> Result<u32> {
		self.prompter
			.prompt_enum(&self.extend(prompt), variants)
			.await
	}

	async fn prompt_text(&self, prompt: &Prompt, echo: bool) -> Result<String> {
		self.prompter.prompt_text(&self.extend(prompt), echo).await
	}

	async fn display_text(&self, prompt: &Prompt, error: bool) -> Result<()> {
		self.prompter
			.display_text(&self.extend(prompt), error)
			.await
	}
}
