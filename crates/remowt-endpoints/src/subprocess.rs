use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use camino::Utf8PathBuf;
#[cfg(unix)]
use nix::sys::signal::{self, Signal};
#[cfg(unix)]
use nix::unistd::Pid;
use rand::Rng as _;
pub use remowt_link_shared::generated::remowt::subprocess::detached::Client as DetachedClient;
pub use remowt_link_shared::generated::remowt::subprocess::linked::Client as LinkedClient;
use remowt_link_shared::generated::remowt::subprocess::{
	BadMerge, BadSignal, ConnectFailed, IoFailed, KillFailed, NoSuchProcess, SpawnFailed, detached,
	linked, process,
};
pub use remowt_link_shared::generated::remowt::subprocess::{
	DetachedOutput, DetachedProcess, DetachedSpec, EnvVar, ExitStatus, ProcId, Process, SpawnSpec,
	StderrSpec, StdioSpec,
};
use remowt_link_shared::pipe::PipeStream;
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use crate::ChildEnv;
use crate::resume::ResumeId;

pub(crate) const EXITED_RETENTION: Duration = Duration::from_secs(60 * 60);

type Exit = watch::Receiver<Option<ExitStatus>>;

fn command(
	program: &str,
	args: &[String],
	env: &[EnvVar],
	env_clear: bool,
	cwd: Option<&Utf8PathBuf>,
) -> Command {
	let mut cmd = Command::new(program);
	cmd.args(args);
	if env_clear {
		cmd.env_clear();
	}
	for EnvVar { key, value } in env {
		cmd.env(key, value);
	}
	if let Some(cwd) = cwd {
		cmd.current_dir(cwd);
	}
	cmd.kill_on_drop(false);
	cmd
}

fn watch_exit(mut child: Child, program: String) -> (Exit, mpsc::UnboundedSender<()>) {
	let (exit_tx, exit) = watch::channel(None);
	let (terminate, mut terminate_rx) = mpsc::unbounded_channel::<()>();
	tokio::spawn(async move {
		let result = loop {
			tokio::select! {
				result = child.wait() => break result,
				Some(()) = terminate_rx.recv() => {
					if let Err(e) = child.start_kill() {
						warn!(program, "terminating the child failed: {e}");
					}
				}
			}
		};
		let status = match result {
			Ok(status) => exit_status(status),
			Err(e) => {
				warn!(program, "child.wait failed: {e}");
				ExitStatus::Unknown
			}
		};
		let _ = exit_tx.send(Some(status));
	});
	(exit, terminate)
}

async fn exited<E: From<IoFailed>>(mut exit: Exit) -> Result<ExitStatus, E> {
	let status = exit.wait_for(Option::is_some).await.map_err(|_| IoFailed {
		message: "exit channel closed".to_owned(),
	})?;
	Ok(status.clone().unwrap_or(ExitStatus::Unknown))
}

fn spawned<E: From<SpawnFailed>>(cmd: &mut Command) -> Result<(Child, u32), E> {
	let child = cmd.spawn().map_err(|e| SpawnFailed {
		message: e.to_string(),
	})?;
	let pid = child.id().ok_or_else(|| SpawnFailed {
		message: "child exited before pid available".to_owned(),
	})?;
	Ok((child, pid))
}

#[derive(Clone, Default)]
pub struct Linked(ChildEnv);

impl Linked {
	pub fn new(env: ChildEnv) -> Self {
		Self(env)
	}
}

struct LinkedProcess {
	resume: ResumeId,
	pid: u32,
	exit: Exit,
	terminate: mpsc::UnboundedSender<()>,
	#[cfg(windows)]
	_job: Mutex<job::Job>,
}

impl process::Server for LinkedProcess {
	fn resume_id(&self) -> Option<Vec<u8>> {
		self.resume.bytes()
	}

	async fn wait(&self) -> Result<ExitStatus, process::Error> {
		exited(self.exit.clone()).await
	}

	async fn kill(&self, signal: i32) -> Result<(), process::Error> {
		if self.exit.borrow().is_some() {
			return Ok(());
		}
		send_signal(self.pid, &self.terminate, signal)
	}
}

#[cfg(unix)]
impl Drop for LinkedProcess {
	fn drop(&mut self) {
		if self.exit.borrow().is_some() {
			return;
		}
		debug!(
			pid = self.pid,
			"the process was released, killing its group"
		);
		if let Err(e) = signal::killpg(Pid::from_raw(self.pid as i32), Signal::SIGKILL)
			&& e != nix::errno::Errno::ESRCH
		{
			warn!(pid = self.pid, "killing the process group failed: {e}");
		}
	}
}

impl linked::Server<BifConfig> for Linked {
	async fn spawn(&self, _from: Address, spec: SpawnSpec) -> Result<Process, linked::Error> {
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
			return Err(BadMerge {}.into());
		}
		let env = match env_clear {
			true => env,
			false => self.0.with(env).await,
		};

		let mut cmd = command(&program, &args, &env, env_clear, cwd.as_ref());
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
		#[cfg(unix)]
		die_with_agent(&mut cmd);

		let (mut child, pid) = spawned::<linked::Error>(&mut cmd)?;
		#[cfg(windows)]
		let job = match job::Job::new().and_then(|job| job.assign(&child).map(|()| job)) {
			Ok(job) => job,
			Err(e) => {
				let _ = child.start_kill();
				return Err(SpawnFailed {
					message: format!("tying the child to the link: {e}"),
				}
				.into());
			}
		};
		let stdin_handle = child.stdin.take();
		let stdout_handle = child.stdout.take();
		let stderr_handle = child.stderr.take();
		let (exit, terminate) = watch_exit(child, program.clone());
		let process = LinkedProcess {
			resume: ResumeId::new(),
			pid,
			exit,
			terminate,
			#[cfg(windows)]
			_job: Mutex::new(job),
		};

		if let (StdioSpec::Tunnel(pipe), Some(mut stdin_w)) = (stdin, stdin_handle) {
			let sock = pipe.connect().await.map_err(|e| ConnectFailed {
				message: e.to_string(),
			})?;
			tokio::spawn(async move {
				let (mut sr, _) = tokio::io::split(sock);
				let _ = tokio::io::copy(&mut sr, &mut stdin_w).await;
				let _ = stdin_w.shutdown().await;
			});
		}

		match (stdout, stderr, stdout_handle, stderr_handle) {
			(StdioSpec::Tunnel(out_pipe), StderrSpec::MergeWithStdout, Some(out), Some(err)) => {
				let sock = out_pipe.connect().await.map_err(|e| ConnectFailed {
					message: e.to_string(),
				})?;
				tokio::spawn(merge_to_sock(out, err, sock));
			}
			(StdioSpec::Tunnel(out_pipe), err_spec, Some(out), err_opt) => {
				let sock = out_pipe.connect().await.map_err(|e| ConnectFailed {
					message: e.to_string(),
				})?;
				tokio::spawn(pump_to_sock(out, sock));
				if let (StderrSpec::Tunnel(err_pipe), Some(err)) = (err_spec, err_opt) {
					let err_sock = err_pipe.connect().await.map_err(|e| ConnectFailed {
						message: e.to_string(),
					})?;
					tokio::spawn(pump_to_sock(err, err_sock));
				}
			}
			(StdioSpec::Null, StderrSpec::Tunnel(err_pipe), _, Some(err)) => {
				let sock = err_pipe.connect().await.map_err(|e| ConnectFailed {
					message: e.to_string(),
				})?;
				tokio::spawn(pump_to_sock(err, sock));
			}
			_ => {}
		}

		debug!(pid, program, "linked subprocess spawned");
		Ok(Process::new(process))
	}
}

struct DetachedEntry {
	pid: u32,
	program: String,
	args: Vec<String>,
	exit: Exit,
	terminate: mpsc::UnboundedSender<()>,
}

#[derive(Clone, Default)]
pub struct Detached {
	processes: Arc<Mutex<HashMap<ProcId, DetachedEntry>>>,
}

impl Detached {
	pub fn new() -> Self {
		Self::default()
	}

	fn entry<T>(
		&self,
		id: ProcId,
		with: impl FnOnce(&DetachedEntry) -> T,
	) -> Result<T, detached::Error> {
		let processes = self.processes.lock().expect("not poisoned");
		let entry = processes.get(&id).ok_or(NoSuchProcess {})?;
		Ok(with(entry))
	}
}

fn output(target: &DetachedOutput) -> Result<Stdio, detached::Error> {
	match target {
		DetachedOutput::Null => Ok(Stdio::null()),
		DetachedOutput::Path(path) => open_output(path).map(Stdio::from).map_err(|e| {
			SpawnFailed {
				message: format!("opening {path}: {e}"),
			}
			.into()
		}),
	}
}

#[cfg(unix)]
fn open_output(path: &Utf8PathBuf) -> std::io::Result<std::fs::File> {
	use std::os::unix::fs::FileTypeExt as _;
	if std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_fifo()) {
		std::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.open(path)
	} else {
		std::fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(path)
	}
}

#[cfg(not(unix))]
fn open_output(path: &Utf8PathBuf) -> std::io::Result<std::fs::File> {
	std::fs::OpenOptions::new()
		.create(true)
		.append(true)
		.open(path)
}

impl detached::Server<BifConfig> for Detached {
	async fn spawn(&self, _from: Address, spec: DetachedSpec) -> Result<ProcId, detached::Error> {
		let DetachedSpec {
			program,
			args,
			env,
			env_clear,
			cwd,
			stdout,
			stderr,
		} = spec;
		let mut cmd = command(&program, &args, &env, env_clear, cwd.as_ref());
		cmd.stdin(Stdio::null());
		cmd.stdout(output(&stdout)?);
		cmd.stderr(output(&stderr)?);
		let (child, pid) = spawned::<detached::Error>(&mut cmd)?;
		let (exit, terminate) = watch_exit(child, program.clone());
		let id = {
			let mut processes = self.processes.lock().expect("not poisoned");
			let id = loop {
				let id = rand::rng().next_u64();
				if !processes.contains_key(&id) {
					break id;
				}
			};
			processes.insert(
				id,
				DetachedEntry {
					pid,
					program: program.clone(),
					args,
					exit: exit.clone(),
					terminate,
				},
			);
			id
		};
		debug!(id, pid, program, "detached subprocess spawned");
		let processes = self.processes.clone();
		tokio::spawn(async move {
			let _ = exited::<detached::Error>(exit).await;
			tokio::time::sleep(EXITED_RETENTION).await;
			processes.lock().expect("not poisoned").remove(&id);
		});
		Ok(id)
	}

	async fn status(
		&self,
		_from: Address,
		id: ProcId,
	) -> Result<Option<ExitStatus>, detached::Error> {
		self.entry(id, |entry| entry.exit.borrow().clone())
	}

	async fn wait(&self, _from: Address, id: ProcId) -> Result<ExitStatus, detached::Error> {
		let exit = self.entry(id, |entry| entry.exit.clone())?;
		exited(exit).await
	}

	async fn kill(&self, _from: Address, id: ProcId, signal: i32) -> Result<(), detached::Error> {
		let (pid, terminate, gone) = self.entry(id, |entry| {
			(
				entry.pid,
				entry.terminate.clone(),
				entry.exit.borrow().is_some(),
			)
		})?;
		if gone {
			return Ok(());
		}
		send_signal(pid, &terminate, signal)
	}

	async fn list(&self, _from: Address) -> Result<Vec<DetachedProcess>, detached::Error> {
		let processes = self.processes.lock().expect("not poisoned");
		Ok(processes
			.iter()
			.map(|(id, entry)| DetachedProcess {
				id: *id,
				program: entry.program.clone(),
				args: entry.args.clone(),
				pid: entry.pid,
				status: entry.exit.borrow().clone(),
			})
			.collect())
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
fn send_signal<E>(pid: u32, _terminate: &mpsc::UnboundedSender<()>, signal: i32) -> Result<(), E>
where
	E: From<BadSignal> + From<KillFailed>,
{
	let sig = Signal::try_from(signal).map_err(|_| BadSignal { signal })?;
	signal::kill(Pid::from_raw(pid as i32), sig).map_err(|e| {
		KillFailed {
			message: e.to_string(),
		}
		.into()
	})
}

#[cfg(not(unix))]
fn send_signal<E>(_pid: u32, terminate: &mpsc::UnboundedSender<()>, signal: i32) -> Result<(), E>
where
	E: From<BadSignal> + From<KillFailed>,
{
	if signal < 0 {
		return Err(BadSignal { signal }.into());
	}
	if signal == 0 {
		return Ok(());
	}
	terminate.send(()).map_err(|_| {
		KillFailed {
			message: "the child is gone".to_owned(),
		}
		.into()
	})
}

#[cfg(unix)]
fn die_with_agent(cmd: &mut Command) {
	let agent = std::process::id();
	unsafe {
		cmd.pre_exec(move || {
			nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0))?;
			#[cfg(any(target_os = "linux", target_os = "android"))]
			{
				nix::sys::prctl::set_pdeathsig(Signal::SIGKILL)?;
				if nix::unistd::getppid().as_raw() as u32 != agent {
					return Err(std::io::Error::other("the agent is gone"));
				}
			}
			#[cfg(not(any(target_os = "linux", target_os = "android")))]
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
