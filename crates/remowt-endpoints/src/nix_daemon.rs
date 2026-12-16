use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;

use camino::Utf8PathBuf;
use remowt_link_shared::generated::remowt::nix_daemon::service;
pub use remowt_link_shared::generated::remowt::nix_daemon::service::Client as NixDaemonClient;
pub use remowt_link_shared::generated::remowt::nix_daemon::service::Error;
use remowt_link_shared::generated::remowt::nix_daemon::{
	DaemonUnavailable, NetrcFailed, TunnelFailed,
};
use remowt_link_shared::pipe::Pipe;
use remowt_link_shared::{Address, BifConfig};
use std::result::Result;
use tempfile::TempPath;
use tokio::io::{self, AsyncWriteExt as _};
use tokio::process::Command;

#[derive(Clone, Default)]
pub struct NixDaemon;

impl NixDaemon {
	pub fn new() -> Self {
		Self
	}
}

fn stage_netrc(contents: &str) -> Result<(TempPath, Utf8PathBuf), Error> {
	let dir = std::env::var_os("XDG_RUNTIME_DIR")
		.filter(|dir| !dir.is_empty())
		.map(PathBuf::from)
		.unwrap_or_else(std::env::temp_dir);
	let mut file = tempfile::Builder::new()
		.prefix("remowt-netrc.")
		.tempfile_in(dir)
		.map_err(|e| {
			Error::NetrcFailed(NetrcFailed {
				message: e.to_string(),
			})
		})?;
	file.write_all(contents.as_bytes()).map_err(|e| {
		Error::NetrcFailed(NetrcFailed {
			message: e.to_string(),
		})
	})?;
	let path = file.into_temp_path();
	let utf8 = Utf8PathBuf::try_from(path.to_path_buf()).map_err(|e| {
		Error::NetrcFailed(NetrcFailed {
			message: e.to_string(),
		})
	})?;
	Ok((path, utf8))
}

impl NixDaemon {
	async fn serve_store(
		&self,
		store: String,
		program: Option<String>,
		netrc: Option<String>,
		tunnel: Pipe,
	) -> Result<Option<Utf8PathBuf>, Error> {
		// Dial before spawning. The tunnel is the part that can fail or block - it needs a stream on a
		// link with a finite budget - and a daemon spawned first is a daemon left behind when it does.
		// A caller that gives up and retries then adds one process per attempt, which is how a busy
		// host ends up with hundreds of them and no way to recover.
		let tunnel = tunnel.connect().await.map_err(|e| {
			Error::TunnelFailed(TunnelFailed {
				message: e.to_string(),
			})
		})?;
		let (netrc, netrc_path) = netrc.as_deref().map(stage_netrc).transpose()?.unzip();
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
			.map_err(|e| {
				Error::DaemonUnavailable(DaemonUnavailable {
					message: e.to_string(),
				})
			})?;
		let mut stdin = child.stdin.take().expect("piped");
		let mut stdout = child.stdout.take().expect("piped");
		tokio::spawn(async move {
			let (mut tr, mut tw) = io::split(tunnel);
			let to_child = async {
				let _ = io::copy(&mut tr, &mut stdin).await;
				drop(stdin);
			};
			let from_child = async {
				let _ = io::copy(&mut stdout, &mut tw).await;
				let _ = tw.shutdown().await;
			};
			tokio::join!(to_child, from_child);
			let _ = child.wait().await;
			drop(netrc);
		});
		Ok(netrc_path)
	}
}

impl service::Server<BifConfig> for NixDaemon {
	async fn serve_store(
		&self,
		_from: Address,
		store: String,
		program: Option<String>,
		netrc: Option<String>,
		tunnel: Pipe,
	) -> Result<Option<Utf8PathBuf>, Error> {
		NixDaemon::serve_store(self, store, program, netrc, tunnel).await
	}
}
