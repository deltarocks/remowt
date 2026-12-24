use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bifrostlink::{Config, Rpc};
use remowt_link_shared::generated::remowt::prompt::service;
pub use remowt_link_shared::generated::remowt::prompt::service::Client as PromptEndpointsClient;
use remowt_link_shared::{Address, BifConfig, ConnId};

use crate::{Error, Prompt, Prompter, Source};

pub struct PromptEndpoints<P>(pub P);

type Answer<T> = Result<T, Error>;

impl<P> service::Server<BifConfig> for PromptEndpoints<P>
where
	P: Prompter + Send + Sync + 'static,
{
	async fn prompt_enum(
		&self,
		_from: Address,
		prompt: Prompt,
		variants: Vec<String>,
	) -> Answer<u32> {
		let variants: Vec<&str> = variants.iter().map(|v| v.as_str()).collect();
		self.0.prompt_enum(&prompt, &variants).await
	}

	async fn prompt_text(&self, _from: Address, prompt: Prompt, echo: bool) -> Answer<String> {
		self.0.prompt_text(&prompt, echo).await
	}

	async fn display_text(&self, _from: Address, prompt: Prompt, error: bool) -> Answer<()> {
		self.0.display_text(&prompt, error).await
	}
}

impl<C: Config> Prompter for PromptEndpointsClient<C> {
	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> crate::Result<u32> {
		let variants = variants.iter().map(|v| (*v).to_owned()).collect();
		self.prompt_enum(prompt.clone(), variants).await
	}

	async fn prompt_text(&self, prompt: &Prompt, echo: bool) -> crate::Result<String> {
		self.prompt_text(prompt.clone(), echo).await
	}

	async fn display_text(&self, prompt: &Prompt, error: bool) -> crate::Result<()> {
		self.display_text(prompt.clone(), error).await
	}
}

pub fn serve_prompts<P>(rpc: &Rpc<BifConfig>, prompt: P)
where
	P: Prompter + Send + Sync + 'static,
{
	service::Server::register_endpoints(PromptEndpoints(prompt), rpc);
}

#[derive(Clone, Default)]
pub struct PromptSources(Arc<Mutex<HashMap<ConnId, Vec<Source>>>>);

impl PromptSources {
	pub fn set(&self, conn: ConnId, source: Vec<Source>) {
		self.0.lock().expect("lock").insert(conn, source);
	}

	fn extend(&self, from: &Address, mut prompt: Prompt) -> Prompt {
		let known = from
			.conn()
			.and_then(|conn| self.0.lock().expect("lock").get(&conn).cloned())
			.unwrap_or_default();
		prompt.source.splice(0..0, known);
		prompt
	}
}

struct SourcedPromptEndpoints<P> {
	prompter: P,
	sources: PromptSources,
}

impl<P> service::Server<BifConfig> for SourcedPromptEndpoints<P>
where
	P: Prompter + Send + Sync + 'static,
{
	async fn prompt_enum(
		&self,
		from: Address,
		prompt: Prompt,
		variants: Vec<String>,
	) -> Answer<u32> {
		let variants: Vec<&str> = variants.iter().map(|v| v.as_str()).collect();
		let prompt = self.sources.extend(&from, prompt);
		self.prompter.prompt_enum(&prompt, &variants).await
	}

	async fn prompt_text(&self, from: Address, prompt: Prompt, echo: bool) -> Answer<String> {
		let prompt = self.sources.extend(&from, prompt);
		self.prompter.prompt_text(&prompt, echo).await
	}

	async fn display_text(&self, from: Address, prompt: Prompt, error: bool) -> Answer<()> {
		let prompt = self.sources.extend(&from, prompt);
		self.prompter.display_text(&prompt, error).await
	}
}

pub fn serve_prompts_by_conn<P>(rpc: &Rpc<BifConfig>, prompt: P) -> PromptSources
where
	P: Prompter + Send + Sync + 'static,
{
	let sources = PromptSources::default();
	service::Server::register_endpoints(
		SourcedPromptEndpoints {
			prompter: prompt,
			sources: sources.clone(),
		},
		rpc,
	);
	sources
}
