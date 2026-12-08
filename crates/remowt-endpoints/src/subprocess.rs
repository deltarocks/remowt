use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use nix::sys::signal::{self, Signal};
#[cfg(unix)]
use nix::unistd::Pid;
use remowt_link_shared::generated::remowt::subprocess::service;
pub use remowt_link_shared::generated::remowt::subprocess::service::Client as SubprocessClient;
pub use remowt_link_shared::generated::remowt::subprocess::{
	EnvVar, Error, ProcId, SpawnSpec, StderrSpec, StdioSpec,
};
use remowt_link_shared::pipe::PipeStream;
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

const EXITED_RETENTION: Duration = Duration::from_secs(60 * 60);

struct ChildState {
	pid: u32,
	exit_rx: watch::Receiver<Option<Option<i32>>>,
	terminate: mpsc::UnboundedSender<()>,
}

#[derive(Clone, Default)]
pub struct Subprocess {
	children: Arc<Mutex<HashMap<ProcId, ChildState>>>,
	next_id: Arc<AtomicU64>,
}

impl Subprocess {
	pub fn new() -> Self {
		Self::default()
	}
}

impl Subprocess {
	async fn spawn(&self, spec: SpawnSpec) -> Result<ProcId, Error> {
		let SpawnSpec {
			program,
			args,
			env,
			env_clear,
			cwd,
			stdin,
			stdout,
			stderr,
		} = spec;

		if matches!(stderr, StderrSpec::MergeWithStdout) && !matches!(stdout, StdioSpec::Tunnel(_))
		{
			return Err(Error::BadMerge);
		}

		let mut cmd = Command::new(&program);
		cmd.args(&args);
		if env_clear {
			cmd.env_clear();
		}
		for EnvVar { key, value } in &env {
			cmd.env(key, value);
		}
		if let Some(cwd) = &cwd {
			cmd.current_dir(cwd);
		}
		cmd.stdin(match &stdin {
			StdioSpec::Tunnel(_) => Stdio::piped(),
			StdioSpec::Null => Stdio::null(),
		});
		cmd.stdout(match &stdout {
			StdioSpec::Tunnel(_) => Stdio::piped(),
			StdioSpec::Null => Stdio::null(),
		});
		cmd.stderr(match &stderr {
			StderrSpec::Tunnel(_) | StderrSpec::MergeWithStdout => Stdio::piped(),
			StderrSpec::Null => Stdio::null(),
		});
		cmd.kill_on_drop(false);

		let mut child = cmd.spawn().map_err(|e| Error::Spawn(e.to_string()))?;
		let pid = child
			.id()
			.ok_or_else(|| Error::Spawn("child exited before pid available".to_owned()))?;

		if let StdioSpec::Tunnel(pipe) = stdin {
			let sock = pipe
				.connect()
				.await
				.map_err(|e| Error::Connect(e.to_string()))?;
			let mut stdin_w = child.stdin.take().expect("piped");
			tokio::spawn(async move {
				let (mut sr, _) = tokio::io::split(sock);
				let _ = tokio::io::copy(&mut sr, &mut stdin_w).await;
				let _ = stdin_w.shutdown().await;
			});
		}

		let stdout_handle = child.stdout.take();
		let stderr_handle = child.stderr.take();

		match (stdout, stderr, stdout_handle, stderr_handle) {
			(StdioSpec::Tunnel(out_pipe), StderrSpec::MergeWithStdout, Some(out), Some(err)) => {
				let sock = out_pipe
					.connect()
					.await
					.map_err(|e| Error::Connect(e.to_string()))?;
				tokio::spawn(merge_to_sock(out, err, sock));
			}
			(StdioSpec::Tunnel(out_pipe), err_spec, Some(out), err_opt) => {
				let sock = out_pipe
					.connect()
					.await
					.map_err(|e| Error::Connect(e.to_string()))?;
				tokio::spawn(pump_to_sock(out, sock));
				if let (StderrSpec::Tunnel(err_pipe), Some(err)) = (err_spec, err_opt) {
					let err_sock = err_pipe
						.connect()
						.await
						.map_err(|e| Error::Connect(e.to_string()))?;
					tokio::spawn(pump_to_sock(err, err_sock));
				}
			}
			(StdioSpec::Null, StderrSpec::Tunnel(err_pipe), _, Some(err)) => {
				let sock = err_pipe
					.connect()
					.await
					.map_err(|e| Error::Connect(e.to_string()))?;
				tokio::spawn(pump_to_sock(err, sock));
			}
			_ => {}
		}

		let (exit_tx, exit_rx) = watch::channel(None);
		let (terminate, mut terminate_rx) = mpsc::unbounded_channel::<()>();
		let id = self.next_id.fetch_add(1, Ordering::Relaxed);
		self.children.lock().expect("not poisoned").insert(
			id,
			ChildState {
				pid,
				exit_rx,
				terminate,
			},
		);

		debug!(id, pid, program, "subprocess spawned");
		let children = self.children.clone();
		tokio::spawn(async move {
			let result = loop {
				tokio::select! {
					result = child.wait() => break result,
					Some(()) = terminate_rx.recv() => {
						if let Err(e) = child.start_kill() {
							warn!(id, "terminating the child failed: {e}");
						}
					}
				}
			};
			let code = match result {
				Ok(status) => status.code(),
				Err(e) => {
					warn!(id, "child.wait failed: {e}");
					None
				}
			};
			let _ = exit_tx.send(Some(code));
			tokio::time::sleep(EXITED_RETENTION).await;
			children.lock().expect("not poisoned").remove(&id);
		});

		Ok(id)
	}

	async fn wait(&self, id: ProcId) -> Result<Option<i32>, Error> {
		let mut rx = {
			let map = self.children.lock().expect("not poisoned");
			let entry = map.get(&id).ok_or(Error::NoSuchProcess)?;
			entry.exit_rx.clone()
		};
		rx.wait_for(|v| v.is_some())
			.await
			.map_err(|_| Error::Io("exit channel closed".to_owned()))?;
		let code = rx.borrow().flatten();
		Ok(code)
	}

	async fn kill(&self, id: ProcId, signal: i32) -> Result<(), Error> {
		let (pid, terminate) = {
			let map = self.children.lock().expect("not poisoned");
			let entry = map.get(&id).ok_or(Error::NoSuchProcess)?;
			if entry.exit_rx.borrow().is_some() {
				return Ok(());
			}
			(entry.pid, entry.terminate.clone())
		};
		send_signal(pid, &terminate, signal)
	}
}

impl service::Server<BifConfig> for Subprocess {
	async fn spawn(
		&self,
		_from: Address,
		spec: SpawnSpec,
	) -> Result<Result<ProcId, Error>, remowt_link_shared::Error> {
		Ok(Subprocess::spawn(self, spec).await)
	}
	async fn wait(
		&self,
		_from: Address,
		id: ProcId,
	) -> Result<Result<Option<i32>, Error>, remowt_link_shared::Error> {
		Ok(Subprocess::wait(self, id).await)
	}
	async fn kill(
		&self,
		_from: Address,
		id: ProcId,
		signal: i32,
	) -> Result<Result<(), Error>, remowt_link_shared::Error> {
		Ok(Subprocess::kill(self, id, signal).await)
	}
}

async fn pump_to_sock<R>(mut from: R, sock: PipeStream)
where
	R: tokio::io::AsyncRead + Unpin,
{
	let (_, mut sw) = tokio::io::split(sock);
	if tokio::io::copy(&mut from, &mut sw).await.is_err() {
		let _ = tokio::io::copy(&mut from, &mut tokio::io::sink()).await;
	}
	let _ = sw.shutdown().await;
}

async fn merge_to_sock(mut stdout: ChildStdout, mut stderr: ChildStderr, sock: PipeStream) {
	let (_, mut sw) = tokio::io::split(sock);
	let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
	let tx_out = tx.clone();
	let out_pump = tokio::spawn(async move {
		let mut buf = vec![0u8; 4096];
		loop {
			match stdout.read(&mut buf).await {
				Ok(0) | Err(_) => break,
				Ok(n) => {
					if tx_out.send(buf[..n].to_vec()).await.is_err() {
						break;
					}
				}
			}
		}
	});
	let err_pump = tokio::spawn(async move {
		let mut buf = vec![0u8; 4096];
		loop {
			match stderr.read(&mut buf).await {
				Ok(0) | Err(_) => break,
				Ok(n) => {
					if tx.send(buf[..n].to_vec()).await.is_err() {
						break;
					}
				}
			}
		}
	});
	let mut writable = true;
	while let Some(chunk) = rx.recv().await {
		if writable && sw.write_all(&chunk).await.is_err() {
			writable = false;
		}
	}
	let _ = out_pump.await;
	let _ = err_pump.await;
	let _ = sw.shutdown().await;
}

#[cfg(unix)]
fn send_signal(pid: u32, _terminate: &mpsc::UnboundedSender<()>, signal: i32) -> Result<(), Error> {
	let sig = Signal::try_from(signal).map_err(|_| Error::BadSignal(signal))?;
	signal::kill(Pid::from_raw(pid as i32), sig).map_err(|e| Error::Kill(e.to_string()))
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, terminate: &mpsc::UnboundedSender<()>, signal: i32) -> Result<(), Error> {
	if signal < 0 {
		return Err(Error::BadSignal(signal));
	}
	if signal == 0 {
		return Ok(());
	}
	terminate
		.send(())
		.map_err(|_| Error::Kill("the child is gone".to_owned()))
}
