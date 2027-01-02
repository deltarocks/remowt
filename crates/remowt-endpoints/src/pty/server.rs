use std::sync::{Arc, Mutex};

use remowt_link_shared::generated::remowt::pty::{
	ConnectFailed, IoFailed, ShellEnded, service, shell,
};
use remowt_link_shared::pipe::{Pipe, PipeStream};
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::{oneshot, watch};
use tracing::{debug, info, warn};

#[cfg(any(target_os = "linux", target_os = "android"))]
use super::linux as sys;
#[cfg(windows)]
use super::windows as sys;
use super::{Error, Foreground, Shell, ShellSpec};
use crate::ChildEnv;
use crate::resume::ResumeId;
use crate::subprocess::ExitStatus;

#[derive(Clone, Default)]
pub struct Pty(ChildEnv);

impl Pty {
	pub fn new(env: ChildEnv) -> Self {
		Self(env)
	}

	async fn open(&self, tunnel: Pipe, mut spec: ShellSpec) -> Result<Shell, Error> {
		if !spec.env_clear {
			spec.env = self.0.with(spec.env).await;
		}
		open(tunnel, spec).await
	}
}

struct ShellHandle {
	resume: ResumeId,
	resizer: Arc<Mutex<Option<Arc<sys::Resizer>>>>,
	exit: watch::Receiver<Option<ExitStatus>>,
	_release: oneshot::Sender<()>,
}

impl ShellHandle {
	fn running(&self) -> Result<Arc<sys::Resizer>, shell::Error> {
		let resizer = self.resizer.lock().expect("not poisoned").clone();
		Ok(resizer.ok_or(ShellEnded {})?)
	}
}

impl shell::Server for ShellHandle {
	fn resume_id(&self) -> Option<Vec<u8>> {
		self.resume.bytes()
	}

	async fn resize(&self, cols: u16, rows: u16) -> Result<(), shell::Error> {
		self.running()?.resize(cols, rows)
	}

	async fn foreground(&self) -> Result<Foreground, shell::Error> {
		Ok(self.running()?.foreground())
	}

	async fn wait(&self) -> Result<ExitStatus, shell::Error> {
		let status = self
			.exit
			.clone()
			.wait_for(Option::is_some)
			.await
			.map_err(|_| IoFailed {
				message: "the shell ended without a status".to_owned(),
			})?
			.clone();
		Ok(status.unwrap_or(ExitStatus::Unknown))
	}
}

async fn open(tunnel: Pipe, spec: ShellSpec) -> Result<Shell, Error> {
	let sys::Shell {
		mut output,
		input,
		resizer,
		process,
		program,
	} = sys::spawn(spec).await?;
	let sock = match tunnel.connect().await {
		Ok(sock) => sock,
		Err(e) => {
			tokio::spawn(async move { end(&program, process, output).await });
			return Err(ConnectFailed {
				message: e.to_string(),
			}
			.into());
		}
	};
	debug!(program, "shell opened");
	let resizer = Arc::new(Mutex::new(Some(resizer)));
	let (exit_tx, exit) = watch::channel(None);
	let (release, released) = oneshot::channel::<()>();
	let running = resizer.clone();
	tokio::spawn(async move {
		tokio::select! {
			() = pump(&program, &mut output, input, sock) => {}
			_ = released => debug!(program, "the shell was released"),
		}
		let status = end(&program, process, output).await;
		running.lock().expect("not poisoned").take();
		let _ = exit_tx.send(Some(status.clone()));
		info!(program, ?status, "shell closed");
	});
	Ok(Shell::new(ShellHandle {
		resume: ResumeId::new(),
		resizer,
		exit,
		_release: release,
	}))
}

async fn end(
	program: &str,
	process: sys::Process,
	mut output: impl AsyncRead + Unpin,
) -> ExitStatus {
	let ended = process.end();
	tokio::pin!(ended);
	let mut nowhere = tokio::io::sink();
	let discarded = tokio::io::copy(&mut output, &mut nowhere);
	tokio::select! {
		status = &mut ended => status,
		result = discarded => {
			if let Err(e) = result {
				warn!(program, "discarding the shell's output failed: {e}");
			}
			ended.await
		}
	}
}

async fn pump(
	program: &str,
	mut from_shell: impl AsyncRead + Unpin,
	mut to_shell: impl AsyncWrite + Unpin,
	sock: PipeStream,
) {
	let (mut from_client, mut to_client) = tokio::io::split(sock);
	let output = async {
		if let Err(e) = tokio::io::copy(&mut from_shell, &mut to_client).await {
			warn!(program, "the shell's output ended: {e}");
		}
		let _ = to_client.shutdown().await;
	};
	let input = async {
		if let Err(e) = tokio::io::copy(&mut from_client, &mut to_shell).await {
			debug!(program, "the client's input ended: {e}");
		}
	};
	tokio::select! {
		() = output => {}
		() = input => debug!(program, "the client went"),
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
	) -> Result<Shell, Error> {
		let spec = ShellSpec {
			program: None,
			args: Vec::new(),
			env: Vec::new(),
			env_clear: false,
			cwd: None,
			term,
			cols,
			rows,
		};
		self.open(tunnel, spec).await
	}

	async fn open_shell_with(
		&self,
		_from: Address,
		tunnel: Pipe,
		spec: ShellSpec,
	) -> Result<Shell, Error> {
		self.open(tunnel, spec).await
	}
}
