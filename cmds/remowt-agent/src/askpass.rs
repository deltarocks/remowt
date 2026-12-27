use std::borrow::Cow;

use remowt_ui_prompt::{Prompt, Source, askpass};

pub async fn ask(prompt: &str, description: String) -> anyhow::Result<()> {
	askpass::run(
		Prompt::new(prompt)
			.message(description)
			.source(Source(Cow::Borrowed("remowt-askpass"))),
	)
	.await?;
	Ok(())
}
