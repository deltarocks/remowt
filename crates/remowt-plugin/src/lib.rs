use anyhow::Result;
use bifrostlink::{Rpc, Rtt};
use remowt_link_shared::port::watched_port;
use tokio::runtime::Builder;

pub mod host;

pub use bifrostlink;
pub use remowt_link_shared::{self, Address, BifConfig};

pub fn plugin_index() -> Result<u16> {
	let arg = std::env::args()
		.nth(1)
		.ok_or_else(|| anyhow::anyhow!("missing plugin index argument"))?;
	arg.parse()
		.map_err(|e| anyhow::anyhow!("invalid plugin index {arg:?}: {e}"))
}

pub fn host_address() -> Result<Address> {
	let arg = std::env::args()
		.nth(2)
		.ok_or_else(|| anyhow::anyhow!("missing host address argument"))?;
	serde_json::from_str(&arg).map_err(|e| anyhow::anyhow!("invalid host address {arg:?}: {e}"))
}

pub fn run<F>(register: F) -> Result<()>
where
	F: FnOnce(&Rpc<BifConfig>),
{
	tracing_subscriber::fmt()
		.with_writer(std::io::stderr)
		.init();

	let index = plugin_index()?;
	let host = host_address()?;
	let runtime = Builder::new_current_thread().enable_all().build()?;
	let result = runtime.block_on(async move {
		let conn = host
			.conn()
			.ok_or_else(|| anyhow::anyhow!("host address {host:?} is not an agent"))?;
		let rpc = Rpc::<BifConfig>::new(Address::Plugin(conn, index));
		let (port, closed) = watched_port(tokio::io::stdin(), tokio::io::stdout());
		rpc.add_direct(host, port, Rtt(0))?;
		register(&rpc);
		let _ = closed.await;
		Ok(())
	});
	runtime.shutdown_background();
	result
}
