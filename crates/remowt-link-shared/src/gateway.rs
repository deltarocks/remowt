use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow};
use bifrostlink::{Rpc, Rtt, hello};
use tokio::net::{UnixListener, UnixStream};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::link::trusted;
use crate::port::child_port;
use crate::{Address, BifConfig};

pub const SOCKET_ENV: &str = "REMOWT_AGENT_SOCKET";

pub const SOCKET_NAME: &str = "agent.sock";

pub fn local_socket() -> anyhow::Result<PathBuf> {
	let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR not set")?;
	Ok(PathBuf::from(dir).join("remowt-local-agent"))
}

pub fn socket_path() -> anyhow::Result<PathBuf> {
	match std::env::var_os(SOCKET_ENV) {
		Some(p) => Ok(PathBuf::from(p)),
		None => local_socket(),
	}
}

pub async fn serve(rpc: Rpc<BifConfig>, path: &Path) -> anyhow::Result<()> {
	let _ = tokio::fs::remove_file(path).await;
	let listener = UnixListener::bind(path)
		.with_context(|| format!("binding agent gateway at {}", path.display()))?;
	let conn = rpc.me().conn();
	tokio::spawn(async move {
		loop {
			let stream = match listener.accept().await {
				Ok((stream, _)) => stream,
				Err(e) => {
					warn!("gateway accept failed: {e}");
					continue;
				}
			};
			let address = Address::Ephemeral(conn, Uuid::new_v4());
			debug!("gateway client {address:?}");
			let rpc = rpc.clone();
			tokio::spawn(async move {
				let (rx, tx) = stream.into_split();
				let given = address.clone();
				let trusted = trusted();
				let me = rpc.me();
				let link = hello::accept(child_port(rx, tx), &trusted, &me, |_, _| Ok(given));
				match link.await {
					Ok(link) => {
						if let Err(e) = rpc.add_link(link, Rtt(0)) {
							warn!("gateway client {address:?}: {e}");
						}
					}
					Err(e) => warn!("gateway client {address:?}: {e}"),
				}
			});
		}
	});
	Ok(())
}

pub async fn connect(path: &Path) -> anyhow::Result<Rpc<BifConfig>> {
	let stream = UnixStream::connect(path)
		.await
		.with_context(|| format!("connecting to agent gateway at {}", path.display()))?;
	let (rx, tx) = stream.into_split();
	let link = hello::connect::<Address>(child_port(rx, tx), &trusted(), None)
		.await
		.context("linking to the agent gateway")?;
	let rpc = Rpc::<BifConfig>::new(link.me().clone());
	rpc.add_link(link, Rtt(0))?;
	rpc.wait_for_connection_to(Address::User)
		.await
		.map_err(|_| anyhow!("no route to the User through the agent"))?;
	Ok(rpc)
}
