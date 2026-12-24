use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use bifrostlink::Resource;
use camino::Utf8PathBuf;
use remowt_endpoints::fs::FsClient;
use remowt_link_shared::BifConfig;
use tokio::net::UnixStream;
use tracing::{debug, error};

use crate::{ExposedUnix, Remowt};

mod filter;
mod tagstruct;

pub struct ForwardedSound {
	socket: Utf8PathBuf,
	_exposed: ExposedUnix,
	_dir: Resource<Utf8PathBuf>,
}

impl ForwardedSound {
	/// Environment variables for applications on the agent's machine. Those that prefer PipeWire
	/// find none, so that they use PulseAudio instead of the machine's own speakers.
	pub fn environment(&self) -> [(&'static str, String); 2] {
		[
			("PULSE_SERVER", format!("unix:{}", self.socket)),
			("PIPEWIRE_REMOTE", format!("{}.no-pipewire", self.socket)),
		]
	}
}

/// The PulseAudio socket of the local desktop, if there is one.
pub fn local_sound() -> Result<PathBuf> {
	if let Some(server) = std::env::var_os("PULSE_SERVER") {
		let server = server
			.to_str()
			.context("PULSE_SERVER is not utf-8")?
			.to_owned();
		return match server.strip_prefix("unix:") {
			Some(path) => Ok(path.into()),
			None if server.starts_with('/') => Ok(server.into()),
			None => bail!("PULSE_SERVER is not a unix socket"),
		};
	}
	let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?;
	let socket = PathBuf::from(runtime).join("pulse/native");
	if !socket.exists() {
		bail!("no sound server at {}", socket.display());
	}
	Ok(socket)
}

impl Remowt {
	pub async fn forward_sound(&self, local: &Path, host: &str) -> Result<ForwardedSound> {
		UnixStream::connect(local)
			.await
			.with_context(|| format!("connecting to the sound server at {}", local.display()))?;
		let fs: FsClient<BifConfig> = self.endpoints();
		let dir = fs
			.mktemp_dir()
			.await
			.map_err(|e| anyhow!("agent failed to create a directory: {e}"))?;
		let socket = dir.join("native");
		let local: Arc<Path> = local.into();
		let host: Arc<str> = host.into();
		let exposed = self
			.expose_unix(&socket, move |client| {
				let local = local.clone();
				let host = host.clone();
				async move {
					let server = match UnixStream::connect(&*local).await {
						Ok(server) => server,
						Err(e) => {
							error!("connecting to the local sound server failed: {e}");
							return;
						}
					};
					if let Err(e) = filter::serve(&host, client, server).await {
						debug!("a remote sound connection ended: {e}");
					}
				}
			})
			.await?;
		Ok(ForwardedSound {
			socket,
			_exposed: exposed,
			_dir: dir,
		})
	}
}
