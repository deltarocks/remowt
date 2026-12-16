use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use remowt_link_shared::generated::remowt::pty::service;
use remowt_link_shared::pipe::{Pipe, PipeStream};
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::watch;
use tracing::{debug, info, warn};

#[cfg(target_os = "linux")]
use super::linux as sys;
#[cfg(windows)]
use super::windows as sys;
use remowt_link_shared::generated::remowt::pty::{ConnectFailed, IoFailed, NoSuchShell};

use super::{Error, ShellId, ShellSpec};
use crate::subprocess::{EXITED_RETENTION, ExitStatus};

struct Entry {
	resizer: Option<Arc<sys::Resizer>>,
	exit: watch::Receiver<Option<ExitStatus>>,
}

#[derive(Clone, Default)]
pub struct Pty {
	shells: Arc<Mutex<HashMap<ShellId, Entry>>>,
	next_id: Arc<AtomicU64>,
}

impl Pty {
	pub fn new() -> Self {
		Self::default()
	}

	async fn open_shell(
		&self,
		tunnel: Pipe,
		term: String,
		cols: u16,
		rows: u16,
	) -> Result<ShellId, Error> {
		let spec = ShellSpec {
			program: None,
			args: Vec::new(),
			env: Vec::new(),
			cwd: None,
			term,
			cols,
			rows,
		};
		self.open_shell_with(tunnel, spec).await
	}

	async fn open_shell_with(&self, tunnel: Pipe, spec: ShellSpec) -> Result<ShellId, Error> {
		let sys::Shell {
			output,
			input,
			resizer,
			process,
			program,
		} = sys::spawn(spec).await?;
		let id = self.next_id.fetch_add(1, Ordering::Relaxed);
		let (exit_tx, exit) = watch::channel(None);
		self.shells.lock().expect("not poisoned").insert(
			id,
			Entry {
				resizer: Some(resizer),
				exit,
			},
		);
		let sock = match tunnel.connect().await {
			Ok(sock) => sock,
			Err(e) => {
				self.shells.lock().expect("not poisoned").remove(&id);
				process.end().await;
				return Err(Error::ConnectFailed(ConnectFailed {
					message: e.to_string(),
				}));
			}
		};
		debug!(id, program, "shell opened");
		let shells = self.shells.clone();
		tokio::spawn(async move {
			pump(id, output, input, sock).await;
			let status = process.end().await;
			if let Some(entry) = shells.lock().expect("not poisoned").get_mut(&id) {
				entry.resizer = None;
			}
			let _ = exit_tx.send(Some(status.clone()));
			info!(id, ?status, "shell closed");
			tokio::time::sleep(EXITED_RETENTION).await;
			shells.lock().expect("not poisoned").remove(&id);
		});
		Ok(id)
	}

	async fn resize(&self, id: ShellId, cols: u16, rows: u16) -> Result<(), Error> {
		let resizer = self
			.shells
			.lock()
			.expect("not poisoned")
			.get(&id)
			.and_then(|entry| entry.resizer.clone())
			.ok_or(Error::NoSuchShell(NoSuchShell {}))?;
		resizer.resize(cols, rows)
	}

	async fn wait_shell(&self, id: ShellId) -> Result<ExitStatus, Error> {
		let mut exit = self
			.shells
			.lock()
			.expect("not poisoned")
			.get(&id)
			.ok_or(Error::NoSuchShell(NoSuchShell {}))?
			.exit
			.clone();
		let status = exit
			.wait_for(Option::is_some)
			.await
			.map_err(|_| {
				Error::IoFailed(IoFailed {
					message: "the shell ended without a status".to_owned(),
				})
			})?
			.clone();
		Ok(status.unwrap_or(ExitStatus::Unknown))
	}
}

async fn pump(
	id: ShellId,
	mut from_shell: impl AsyncRead + Unpin,
	mut to_shell: impl AsyncWrite + Unpin,
	sock: PipeStream,
) {
	let (mut from_client, mut to_client) = tokio::io::split(sock);
	let output = async {
		if let Err(e) = tokio::io::copy(&mut from_shell, &mut to_client).await {
			warn!(id, "the shell's output ended: {e}");
		}
		let _ = to_client.shutdown().await;
	};
	let input = async {
		if let Err(e) = tokio::io::copy(&mut from_client, &mut to_shell).await {
			debug!(id, "the client's input ended: {e}");
		}
	};
	tokio::select! {
		() = output => {}
		() = input => debug!(id, "the client went"),
	}
}

impl service::Server<BifConfig> for Pty {
	async fn open_shell(
		&self,
		_from: Address,
		tunnel: Pipe,
		term: String,
		cols: u16,
		rows: u16,
	) -> Result<ShellId, Error> {
		Pty::open_shell(self, tunnel, term, cols, rows).await
	}
	async fn open_shell_with(
		&self,
		_from: Address,
		tunnel: Pipe,
		spec: ShellSpec,
	) -> Result<ShellId, Error> {
		Pty::open_shell_with(self, tunnel, spec).await
	}
	async fn resize(&self, _from: Address, id: ShellId, cols: u16, rows: u16) -> Result<(), Error> {
		Pty::resize(self, id, cols, rows).await
	}
	async fn wait_shell(&self, _from: Address, id: ShellId) -> Result<ExitStatus, Error> {
		Pty::wait_shell(self, id).await
	}
}
