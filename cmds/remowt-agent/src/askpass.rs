use std::borrow::Cow;
use std::io::Write as _;

use remowt_link_shared::{Address, BifConfig, gateway};
use remowt_ui_prompt::bifrost::PromptEndpointsClient;
use remowt_ui_prompt::{Prompt, Prompter, Source};

pub async fn ask(prompt: &str, description: String) -> anyhow::Result<()> {
	let rpc = gateway::connect(&gateway::socket_path()?).await?;
	let prompter = PromptEndpointsClient::<BifConfig>::new(rpc.remote(Address::User));
	let prompt = Prompt::new(prompt)
		.message(description)
		.source(Source(Cow::Borrowed("remowt-askpass")));
	let password = Prompter::prompt_text(&prompter, &prompt, false).await?;

	let mut out = std::io::stdout().lock();
	out.write_all(password.as_bytes())?;
	out.write_all(b"\n")?;
	out.flush()?;
	Ok(())
}
