use bifrostlink::error::ErrorT;
use bifrostlink::{request, AddressT, Rpc};
use serde::{Deserialize, Serialize};

use crate::{Error, Prompter, Source};

pub struct BifrostPrompter<A: AddressT, E: ErrorT> {
	pub address: A,
	pub rpc: Rpc<A, E>,
}

#[derive(Serialize, Deserialize)]
struct EnumRequest {
	prompt: String,
	description: String,
	variants: Vec<String>,
	source: Vec<Source>,
}
#[derive(Serialize, Deserialize)]
struct EnumResponse {
	value: u32,
}
request!(EnumRequest => EnumResponse);

#[derive(Serialize, Deserialize)]
struct TextRequest {
	echo: bool,
	prompt: String,
	description: String,
	source: Vec<Source>,
}
#[derive(Serialize, Deserialize)]
struct TextResponse {
	value: String,
}
request!(TextRequest => TextResponse);

#[derive(Serialize, Deserialize)]
struct DisplayRequest {
	error: bool,
	description: String,
	source: Vec<Source>,
}
request!(DisplayRequest => ());

impl<A: AddressT, E: ErrorT> Prompter for BifrostPrompter<A, E>
where
	crate::Error: From<E>,
{
	async fn prompt_enum(
		&self,
		prompt: &str,
		description: &str,
		variants: &[&str],
		source: &[crate::Source],
	) -> crate::Result<u32> {
		let res = self
			.rpc
			.request(
				self.address.clone(),
				&EnumRequest {
					prompt: prompt.to_owned(),
					description: description.to_owned(),
					variants: variants.into_iter().map(|v| (*v).to_owned()).collect(),
					source: source.to_vec(),
				},
			)
			.await?;
		Ok(res.value)
	}

	async fn prompt_text(
		&self,
		echo: bool,
		prompt: &str,
		description: &str,
		source: &[crate::Source],
	) -> crate::Result<String> {
		let res = self
			.rpc
			.request(
				self.address.clone(),
				&TextRequest {
					echo,
					prompt: prompt.to_owned(),
					description: description.to_owned(),
					source: source.to_vec(),
				},
			)
			.await?;
		Ok(res.value)
	}

	async fn display_text(
		&self,
		error: bool,
		description: &str,
		source: &[crate::Source],
	) -> crate::Result<()> {
		self.rpc
			.request(
				self.address.clone(),
				&DisplayRequest {
					error,
					description: description.to_owned(),
					source: source.to_vec(),
				},
			)
			.await?;
		Ok(())
	}
}

pub fn handle_bifrost_prompts<
	P: Prompter + Clone + 'static,
	A: AddressT,
	E: ErrorT + From<Error>,
>(
	rpc: &Rpc<A, E>,
	prompt: P,
) {
	rpc.register_request_handler(true, {
		let prompt = prompt.clone();
		move |_addr, req: EnumRequest| {
			let prompt = prompt.clone();
			async move {
				let i = prompt
					.prompt_enum(
						&req.prompt,
						&req.description,
						&req.variants.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
						&req.source,
					)
					.await?;

				Ok(EnumResponse { value: i })
			}
		}
	});
	rpc.register_request_handler(true, {
		let prompt = prompt.clone();
		move |_addr, req: TextRequest| {
			let prompt = prompt.clone();
			async move {
				let i = prompt
					.prompt_text(req.echo, &req.prompt, &req.description, &req.source)
					.await?;

				Ok(TextResponse { value: i })
			}
		}
	});
	rpc.register_request_handler(true, {
		let prompt = prompt.clone();
		move |_addr, req: DisplayRequest| {
			let prompt = prompt.clone();
			async move {
				prompt
					.display_text(req.error, &req.description, &req.source)
					.await?;

				Ok(())
			}
		}
	});
}
