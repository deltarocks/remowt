use std::io::IsTerminal as _;

use anyhow::{Context as _, Result};
use bifrostlink::{Rpc, Rtt, hello};
use remowt_link_shared::link::trusted;
use remowt_link_shared::port::watched_port;
use tokio::runtime::Builder;

pub mod host;

pub use bifrostlink;
pub use remowt_link_shared::{self, Address, BifConfig};

pub fn run<F>(register: F) -> Result<()>
where
	F: FnOnce(&Rpc<BifConfig>),
{
	tracing_subscriber::fmt()
		.with_writer(std::io::stderr)
		.with_ansi(std::io::stderr().is_terminal())
		.without_time()
		.log_internal_errors(false)
		.init();

	let runtime = Builder::new_current_thread().enable_all().build()?;
	let result = runtime.block_on(async move {
		let (port, closed) = watched_port(tokio::io::stdin(), tokio::io::stdout());
		let link = hello::connect::<Address>(port, &trusted(), None)
			.await
			.context("linking to the agent")?;
		let rpc = Rpc::<BifConfig>::new(link.me().clone());
		register(&rpc);
		rpc.add_link(link, Rtt(0))?;
		let _ = closed.await;
		Ok(())
	});
	runtime.shutdown_background();
	result
}
