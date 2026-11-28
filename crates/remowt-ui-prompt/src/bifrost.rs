use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bifrostlink::{Config, Rpc};
use remowt_link_shared::generated::remowt::prompt::service;
pub use remowt_link_shared::generated::remowt::prompt::service::Client as PromptEndpointsClient;
use remowt_link_shared::{Address, BifConfig, ConnId};

use crate::{Error, Prompter, Source};

pub struct PromptEndpoints<P>(pub P);

type Answer<T> = Result<Result<T, Error>, remowt_link_shared::Error>;

impl<P> service::Server<BifConfig> for PromptEndpoints<P>
where
	P: Prompter + Send + Sync + 'static,
{
	async fn prompt_enum(
		&self,
		_from: Address,
		prompt: String,
		description: String,
		variants: Vec<String>,
		source: Vec<Source>,
	) -> Answer<u32> {
		let variants: Vec<&str> = variants.iter().map(|v| v.as_str()).collect();
		Ok(self
			.0
			.prompt_enum(&prompt, &description, &variants, &source)
			.await)
	}

	async fn prompt_text(
		&self,
		_from: Address,
		echo: bool,
		prompt: String,
		description: String,
		source: Vec<Source>,
	) -> Answer<String> {
		Ok(self
			.0
			.prompt_text(echo, &prompt, &description, &source)
			.await)
	}

	async fn display_text(
		&self,
		_from: Address,
		error: bool,
		description: String,
		source: Vec<Source>,
	) -> Answer<()> {
		Ok(self.0.display_text(error, &description, &source).await)
	}
}

impl<C: Config> Prompter for PromptEndpointsClient<C>
where
	Error: ToString,
{
	async fn prompt_enum(
		&self,
		prompt: &str,
		description: &str,
		variants: &[&str],
		source: &[Source],
	) -> crate::Result<u32> {
		self.prompt_enum(
			prompt.to_owned(),
			description.to_owned(),
			variants.iter().map(|v| (*v).to_owned()).collect(),
			source.to_vec(),
		)
		.await
		.map_err(|e| Error::Remote(e.to_string()))?
	}

	async fn prompt_text(
		&self,
		echo: bool,
		prompt: &str,
		description: &str,
		source: &[Source],
	) -> crate::Result<String> {
		self.prompt_text(
			echo,
			prompt.to_owned(),
			description.to_owned(),
			source.to_vec(),
		)
		.await
		.map_err(|e| Error::Remote(e.to_string()))?
	}

	async fn display_text(
		&self,
		error: bool,
		description: &str,
		source: &[Source],
	) -> crate::Result<()> {
		self.display_text(error, description.to_owned(), source.to_vec())
			.await
			.map_err(|e| Error::Remote(e.to_string()))?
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

	fn of(&self, from: &Address, input: Vec<Source>) -> Vec<Source> {
		let mut out = from
			.conn()
			.and_then(|conn| self.0.lock().expect("lock").get(&conn).cloned())
			.unwrap_or_default();
		out.extend(input);
		out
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
		prompt: String,
		description: String,
		variants: Vec<String>,
		source: Vec<Source>,
	) -> Answer<u32> {
		let variants: Vec<&str> = variants.iter().map(|v| v.as_str()).collect();
		let source = self.sources.of(&from, source);
		Ok(self
			.prompter
			.prompt_enum(&prompt, &description, &variants, &source)
			.await)
	}

	async fn prompt_text(
		&self,
		from: Address,
		echo: bool,
		prompt: String,
		description: String,
		source: Vec<Source>,
	) -> Answer<String> {
		let source = self.sources.of(&from, source);
		Ok(self
			.prompter
			.prompt_text(echo, &prompt, &description, &source)
			.await)
	}

	async fn display_text(
		&self,
		from: Address,
		error: bool,
		description: String,
		source: Vec<Source>,
	) -> Answer<()> {
		let source = self.sources.of(&from, source);
		Ok(self
			.prompter
			.display_text(error, &description, &source)
			.await)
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
