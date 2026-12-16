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
pub use remowt_link_shared::generated::remowt::subprocess::service::Error;
use remowt_link_shared::generated::remowt::subprocess::{
	BadMerge, BadSignal, ConnectFailed, IoFailed, KillFailed, NoSuchProcess, SpawnFailed,
};
pub use remowt_link_shared::generated::remowt::subprocess::{
	EnvVar, ExitStatus, Lifetime, ProcId, SpawnSpec, StderrSpec, StdioSpec,
};
use remowt_link_shared::pipe::PipeStream;
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

pub(crate) const EXITED_RETENTION: Duration = Duration::from_secs(60 * 60);

struct ChildState {
	pid: u32,
	exit_rx: watch::Receiver<Option<ExitStatus>>,
	terminate: mpsc::UnboundedSender<()>,
}

#[derive(Clone, Default)]
pub struct Subprocess {
	children: Arc<Mutex<HashMap<ProcId, ChildState>>>,
	next_id: Arc<AtomicU64>,
	links: Arc<Mutex<LinkScope>>,
}

impl Subprocess {
	pub fn new() -> Self {
		Self::default()
	}
}

impl Subprocess {
	async fn spawn(&self, spec: SpawnSpec, lifetime: Lifetime) -> Result<ProcId, Error> {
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
			return Err(Error::BadMerge(BadMerge {}));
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
		let linked = lifetime == Lifetime::Link;
		#[cfg(unix)]
		if linked {
			die_with_agent(&mut cmd);
		}

		let mut child = cmd.spawn().map_err(|e| {
			Error::SpawnFailed(SpawnFailed {
				message: e.to_string(),
			})
		})?;
		let pid = child.id().ok_or_else(|| {
			Error::SpawnFailed(SpawnFailed {
				message: "child exited before pid available".to_owned(),
			})
		})?;
		let id = self.next_id.fetch_add(1, Ordering::Relaxed);
		if linked {
			let adopted = self
				.links
				.lock()
				.expect("not poisoned")
				.adopt(id, pid, &child);
			if let Err(e) = adopted {
				let _ = child.start_kill();
				return Err(Error::SpawnFailed(SpawnFailed {
					message: format!("tying the child to the link: {e}"),
				}));
			}
		}

		if let StdioSpec::Tunnel(pipe) = stdin {
			let sock = pipe.connect().await.map_err(|e| {
				Error::ConnectFailed(ConnectFailed {
					message: e.to_string(),
				})
			})?;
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
				let sock = out_pipe.connect().await.map_err(|e| {
					Error::ConnectFailed(ConnectFailed {
						message: e.to_string(),
					})
				})?;
				tokio::spawn(merge_to_sock(out, err, sock));
			}
			(StdioSpec::Tunnel(out_pipe), err_spec, Some(out), err_opt) => {
				let sock = out_pipe.connect().await.map_err(|e| {
					Error::ConnectFailed(ConnectFailed {
						message: e.to_string(),
					})
				})?;
				tokio::spawn(pump_to_sock(out, sock));
				if let (StderrSpec::Tunnel(err_pipe), Some(err)) = (err_spec, err_opt) {
					let err_sock = err_pipe.connect().await.map_err(|e| {
						Error::ConnectFailed(ConnectFailed {
							message: e.to_string(),
						})
					})?;
					tokio::spawn(pump_to_sock(err, err_sock));
				}
			}
			(StdioSpec::Null, StderrSpec::Tunnel(err_pipe), _, Some(err)) => {
				let sock = err_pipe.connect().await.map_err(|e| {
					Error::ConnectFailed(ConnectFailed {
						message: e.to_string(),
					})
				})?;
				tokio::spawn(pump_to_sock(err, sock));
			}
			_ => {}
		}

		let (exit_tx, exit_rx) = watch::channel(None);
		let (terminate, mut terminate_rx) = mpsc::unbounded_channel::<()>();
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
		let links = self.links.clone();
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
			let status = match result {
				Ok(status) => exit_status(status),
				Err(e) => {
					warn!(id, "child.wait failed: {e}");
					ExitStatus::Unknown
				}
			};
			links.lock().expect("not poisoned").forget(id);
			let _ = exit_tx.send(Some(status));
			tokio::time::sleep(EXITED_RETENTION).await;
			children.lock().expect("not poisoned").remove(&id);
		});

		Ok(id)
	}

	async fn wait(&self, id: ProcId) -> Result<Option<i32>, Error> {
		Ok(match self.wait_status(id).await? {
			ExitStatus::Code(code) => Some(code),
			ExitStatus::Signal(_) | ExitStatus::Unknown => None,
		})
	}

	async fn wait_status(&self, id: ProcId) -> Result<ExitStatus, Error> {
		let mut rx = {
			let map = self.children.lock().expect("not poisoned");
			let entry = map.get(&id).ok_or(Error::NoSuchProcess(NoSuchProcess {}))?;
			entry.exit_rx.clone()
		};
		rx.wait_for(|v| v.is_some()).await.map_err(|_| {
			Error::IoFailed(IoFailed {
				message: "exit channel closed".to_owned(),
			})
		})?;
		let status = rx.borrow().clone().unwrap_or(ExitStatus::Unknown);
		Ok(status)
	}

	async fn kill(&self, id: ProcId, signal: i32) -> Result<(), Error> {
		let (pid, terminate) = {
			let map = self.children.lock().expect("not poisoned");
			let entry = map.get(&id).ok_or(Error::NoSuchProcess(NoSuchProcess {}))?;
			if entry.exit_rx.borrow().is_some() {
				return Ok(());
			}
			(entry.pid, entry.terminate.clone())
		};
		send_signal(pid, &terminate, signal)
	}

	pub fn end_link(&self) {
		self.links.lock().expect("not poisoned").end();
	}
}

impl service::Server<BifConfig> for Subprocess {
	async fn spawn(&self, _from: Address, spec: SpawnSpec) -> Result<ProcId, Error> {
		Subprocess::spawn(self, spec, Lifetime::Detached).await
	}
	async fn wait(&self, _from: Address, id: ProcId) -> Result<Option<i32>, Error> {
		Subprocess::wait(self, id).await
	}
	async fn kill(&self, _from: Address, id: ProcId, signal: i32) -> Result<(), Error> {
		Subprocess::kill(self, id, signal).await
	}
	async fn spawn_with(
		&self,
		_from: Address,
		spec: SpawnSpec,
		lifetime: Lifetime,
	) -> Result<ProcId, Error> {
		Subprocess::spawn(self, spec, lifetime).await
	}
	async fn wait_status(&self, _from: Address, id: ProcId) -> Result<ExitStatus, Error> {
		Subprocess::wait_status(self, id).await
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
	let sig =
		Signal::try_from(signal).map_err(|_| Error::BadSignal(BadSignal { signal: signal }))?;
	signal::kill(Pid::from_raw(pid as i32), sig).map_err(|e| {
		Error::KillFailed(KillFailed {
			message: e.to_string(),
		})
	})
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, terminate: &mpsc::UnboundedSender<()>, signal: i32) -> Result<(), Error> {
	if signal < 0 {
		return Err(Error::BadSignal(BadSignal { signal: signal }));
	}
	if signal == 0 {
		return Ok(());
	}
	terminate.send(()).map_err(|_| {
		Error::KillFailed(KillFailed {
			message: "the child is gone".to_owned(),
		})
	})
}

#[derive(Default)]
struct LinkScope {
	#[cfg(unix)]
	groups: HashMap<ProcId, u32>,
	#[cfg(windows)]
	job: Option<job::Job>,
}

#[cfg(unix)]
impl LinkScope {
	fn adopt(
		&mut self,
		id: ProcId,
		pid: u32,
		_child: &tokio::process::Child,
	) -> std::io::Result<()> {
		self.groups.insert(id, pid);
		Ok(())
	}

	fn forget(&mut self, id: ProcId) {
		self.groups.remove(&id);
	}

	fn end(&mut self) {
		for (id, group) in self.groups.drain() {
			debug!(id, group, "the link ended, killing the process group");
			if let Err(e) = signal::killpg(Pid::from_raw(group as i32), Signal::SIGKILL)
				&& e != nix::errno::Errno::ESRCH
			{
				warn!(id, group, "killing the process group failed: {e}");
			}
		}
	}
}

#[cfg(windows)]
impl LinkScope {
	fn adopt(
		&mut self,
		_id: ProcId,
		_pid: u32,
		child: &tokio::process::Child,
	) -> std::io::Result<()> {
		if self.job.is_none() {
			self.job = Some(job::Job::new()?);
		}
		self.job.as_ref().expect("made").assign(child)
	}

	fn forget(&mut self, _id: ProcId) {}

	fn end(&mut self) {
		if let Some(job) = self.job.take() {
			debug!("the link ended, terminating its job");
			job.terminate();
		}
	}
}

#[cfg(unix)]
fn die_with_agent(cmd: &mut Command) {
	let agent = std::process::id();
	unsafe {
		cmd.pre_exec(move || {
			nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0))?;
			#[cfg(target_os = "linux")]
			{
				nix::sys::prctl::set_pdeathsig(Signal::SIGKILL)?;
				if nix::unistd::getppid().as_raw() as u32 != agent {
					return Err(std::io::Error::other("the agent is gone"));
				}
			}
			#[cfg(not(target_os = "linux"))]
			let _ = agent;
			Ok(())
		});
	}
}

#[cfg(unix)]
pub(crate) fn exit_status(status: std::process::ExitStatus) -> ExitStatus {
	use std::os::unix::process::ExitStatusExt as _;
	match (status.code(), status.signal()) {
		(Some(code), _) => ExitStatus::Code(code),
		(None, Some(signal)) => ExitStatus::Signal(signal),
		(None, None) => ExitStatus::Unknown,
	}
}

#[cfg(not(unix))]
pub(crate) fn exit_status(status: std::process::ExitStatus) -> ExitStatus {
	match status.code() {
		Some(code) => ExitStatus::Code(code),
		None => ExitStatus::Unknown,
	}
}

#[cfg(windows)]
pub mod job {
	use std::io;
	use std::os::windows::io::{AsRawHandle as _, BorrowedHandle};

	use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
	use windows_sys::Win32::System::JobObjects::{
		AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
		JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
		SetInformationJobObject, TerminateJobObject,
	};

	pub struct Job(HANDLE);

	unsafe impl Send for Job {}

	impl Job {
		pub fn new() -> io::Result<Self> {
			let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
			if handle.is_null() {
				return Err(io::Error::last_os_error());
			}
			let job = Self(handle);
			let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
			info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
			let set = unsafe {
				SetInformationJobObject(
					job.0,
					JobObjectExtendedLimitInformation,
					(&raw const info).cast(),
					size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
				)
			};
			if set == 0 {
				return Err(io::Error::last_os_error());
			}
			Ok(job)
		}

		pub fn assign(&self, child: &tokio::process::Child) -> io::Result<()> {
			let process = child
				.raw_handle()
				.ok_or_else(|| io::Error::other("the child has no handle"))?;
			self.assign_handle(unsafe { BorrowedHandle::borrow_raw(process) })
		}

		pub fn assign_handle(&self, process: BorrowedHandle<'_>) -> io::Result<()> {
			if unsafe { AssignProcessToJobObject(self.0, process.as_raw_handle()) } == 0 {
				return Err(io::Error::last_os_error());
			}
			Ok(())
		}

		pub fn terminate(self) {
			unsafe { TerminateJobObject(self.0, 1) };
		}
	}

	impl Drop for Job {
		fn drop(&mut self) {
			unsafe { CloseHandle(self.0) };
		}
	}
}
