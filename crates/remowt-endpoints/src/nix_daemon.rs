use std::process::Stdio;
use std::sync::Arc;

use bifrostlink::Config;
use bifrostlink::declarative::endpoints;
use remowt_link_shared::iroh_tunnel::{TunnelAddr, TunnelDialer};
use serde::{Deserialize, Serialize};
use std::result::Result;
use tokio::io::{self, AsyncWriteExt as _};
use tokio::process::Command;

#[derive(Clone)]
pub struct NixDaemon {
	dialer: Arc<TunnelDialer>,
}

impl NixDaemon {
	pub fn new(dialer: Arc<TunnelDialer>) -> Self {
		Self { dialer }
	}
}

#[derive(Serialize, Deserialize, Debug, thiserror::Error)]
pub enum Error {
	#[error("nix daemon unavailable: {0}")]
	DaemonUnavailable(String),
	#[error("tunnel socket unavailable: {0}")]
	Tunnel(String),
}

#[endpoints(ns = 4)]
impl NixDaemon {
	#[endpoints(id = 2)]
	async fn serve_store(
		&self,
		store: String,
		program: Option<String>,
		tunnel: TunnelAddr,
	) -> Result<(), Error> {
		// Dial before spawning. The tunnel is the part that can fail or block - it needs a stream on a
		// link with a finite budget - and a daemon spawned first is a daemon left behind when it does.
		// A caller that gives up and retries then adds one process per attempt, which is how a busy
		// host ends up with hundreds of them and no way to recover.
		let tunnel = self
			.dialer
			.connect_tunnel(&tunnel, "nix-daemon")
			.await
			.map_err(|e| Error::Tunnel(e.to_string()))?;
		let mut child = Command::new(program.as_deref().unwrap_or("nix-daemon"))
			.arg("--stdio")
			.arg("--store")
			.arg(&store)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			// Dropping a `Child` does not stop the process by default, so anything that unwinds past
			// here without this leaves the daemon running for good.
			.kill_on_drop(true)
			.spawn()
			.map_err(|e| Error::DaemonUnavailable(e.to_string()))?;
		let mut stdin = child.stdin.take().expect("piped");
		let mut stdout = child.stdout.take().expect("piped");
		tokio::spawn(async move {
			let (mut tr, mut tw) = io::split(tunnel);
			let to_child = async {
				let _ = io::copy(&mut tr, &mut stdin).await;
				let _ = stdin.shutdown().await;
			};
			let from_child = async {
				let _ = io::copy(&mut stdout, &mut tw).await;
				let _ = tw.shutdown().await;
			};
			tokio::join!(to_child, from_child);
			let _ = child.wait().await;
		});
		Ok(())
	}
}
