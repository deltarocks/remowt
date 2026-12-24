use std::path::Path;

use remowt_link_shared::{Address, BifConfig, gateway};
use tracing::debug;

use crate::bifrost::PromptEndpointsClient;
use crate::desktop::DesktopPrompter;
use crate::{Prompt, Prompter, Result};

#[derive(Clone)]
pub struct AutoPrompter {
	remote: Option<PromptEndpointsClient<BifConfig>>,
	fallback: DesktopPrompter,
}

impl AutoPrompter {
	pub async fn new() -> Self {
		let remote = match gateway::local_socket() {
			Ok(path) => Self::try_connect(&path).await,
			Err(e) => {
				debug!("no local gateway socket, drawing prompts here: {e}");
				None
			}
		};
		Self {
			remote,
			fallback: DesktopPrompter::default(),
		}
	}

	async fn try_connect(path: &Path) -> Option<PromptEndpointsClient<BifConfig>> {
		match gateway::connect(path).await {
			Ok(rpc) => Some(PromptEndpointsClient::new(rpc.remote(Address::User))),
			Err(e) => {
				debug!("local prompt agent unavailable, drawing prompts here: {e}");
				None
			}
		}
	}
}

impl Prompter for AutoPrompter {
	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> Result<u32> {
		match &self.remote {
			Some(remote) => Prompter::prompt_enum(remote, prompt, variants).await,
			None => self.fallback.prompt_enum(prompt, variants).await,
		}
	}

	async fn prompt_text(&self, prompt: &Prompt, echo: bool) -> Result<String> {
		match &self.remote {
			Some(remote) => Prompter::prompt_text(remote, prompt, echo).await,
			None => self.fallback.prompt_text(prompt, echo).await,
		}
	}

	async fn display_text(&self, prompt: &Prompt, error: bool) -> Result<()> {
		match &self.remote {
			Some(remote) => Prompter::display_text(remote, prompt, error).await,
			None => self.fallback.display_text(prompt, error).await,
		}
	}
}
