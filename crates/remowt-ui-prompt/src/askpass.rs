use std::fmt::Display;
use std::io::Write as _;

use remowt_link_shared::generated::remowt::prompt::{Cancelled, InputFailed};
use remowt_link_shared::{Address, BifConfig, gateway};

use crate::bifrost::PromptEndpointsClient;
use crate::{Error, Prompt, Prompter, Result};

fn failed(message: impl Display) -> Error {
	Error::InputFailed(InputFailed {
		message: format!("{message:#}"),
	})
}

/// The askpass helper of ssh, sudo and git. Asks through the agent gateway for what the program
/// wants, with its text as the message, and prints the answer. An error has to fail the helper.
pub async fn run(prompt: Prompt) -> Result<()> {
	let socket = gateway::socket_path().map_err(failed)?;
	let rpc = gateway::connect(&socket).await.map_err(failed)?;
	let prompter = PromptEndpointsClient::<BifConfig>::new(rpc.remote(Address::User));
	let kind = std::env::var("SSH_ASKPASS_PROMPT").ok();
	let answer = ask(&prompter, kind.as_deref(), prompt).await?;
	let answer = answer.ok_or(Error::Cancelled(Cancelled {}))? + "\n";
	std::io::stdout()
		.write_all(answer.as_bytes())
		.map_err(failed)
}

// https://man.openbsd.org/ssh.1#SSH_ASKPASS_PROMPT
async fn ask(
	prompter: &impl Prompter,
	kind: Option<&str>,
	mut prompt: Prompt,
) -> Result<Option<String>> {
	match kind {
		Some("confirm") => {
			"Confirm".clone_into(&mut prompt.title);
			let yes = prompter.prompt_radio(&prompt).await?;
			Ok(yes.then(String::new))
		}
		Some("none") => {
			"Notice".clone_into(&mut prompt.title);
			prompter.display_text(&prompt, false).await?;
			Ok(Some(String::new()))
		}
		_ if prompt.message.contains("(yes/no") => {
			"Confirm".clone_into(&mut prompt.title);
			let yes = prompter.prompt_radio(&prompt).await?;
			Ok(Some(if yes { "yes" } else { "no" }.to_owned()))
		}
		_ if prompt.message.starts_with("Username for ") => {
			"Username".clone_into(&mut prompt.title);
			prompter.prompt_text(&prompt, true).await.map(Some)
		}
		_ => prompter.prompt_text(&prompt, false).await.map(Some),
	}
}

#[cfg(test)]
mod tests {
	use super::ask;
	use crate::{Prompt, Prompter, Result};

	struct Says;

	impl Prompter for Says {
		async fn prompt_enum(&self, _: &Prompt, _: &[&str]) -> Result<u32> {
			Ok(1)
		}
		async fn prompt_text(&self, _: &Prompt, echo: bool) -> Result<String> {
			Ok(if echo { "shown" } else { "hidden" }.to_owned())
		}
		async fn display_text(&self, _: &Prompt, _: bool) -> Result<()> {
			Ok(())
		}
	}

	#[tokio::test]
	async fn asks_for_what_the_program_wants() {
		for (kind, message, answer) in [
			(None, "Password for a@b:", "hidden"),
			(None, "Username for 'https://a.b':", "shown"),
			(None, "Continue connecting (yes/no/[fingerprint])?", "yes"),
			(Some("confirm"), "Allow use of key a?", ""),
			(Some("none"), "Confirm user presence", ""),
		] {
			let prompt = Prompt::new("Password").message(message);
			let got = ask(&Says, kind, prompt).await.expect("answered");
			assert_eq!(got.as_deref(), Some(answer), "{message}");
		}
	}
}
