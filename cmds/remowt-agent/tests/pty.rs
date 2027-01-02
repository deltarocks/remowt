#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::Rpc;
use remowt_endpoints::fs::FsClient;
use remowt_endpoints::pty::{Error as PtyError, PtyClient, Shell, ShellSpec};
use remowt_endpoints::subprocess::{
	EnvVar, ExitStatus, LinkedClient, Process, SpawnSpec, StderrSpec, StdioSpec,
};
use remowt_link_shared::generated::remowt::pty::SpawnFailed;
use remowt_link_shared::generated::remowt::pty::shell;
use remowt_link_shared::link;
use remowt_link_shared::pipe::PipeStream;
use remowt_link_shared::port::child_port;
use remowt_link_shared::{Address, BifConfig, ConnId};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const STEP: Duration = Duration::from_secs(20);

fn agent_binary() -> PathBuf {
	std::env::var_os("REMOWT_TEST_AGENT")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_remowt-agent")))
}

struct StdioAgent {
	_agent: Child,
	rpc: Rpc<BifConfig>,
	id: ConnId,
}

struct Stat {
	ppid: i32,
	pgrp: i32,
	session: i32,
}

impl StdioAgent {
	async fn start(env: &[(&str, &Path)]) -> Self {
		Self::start_as(Command::new(agent_binary()), env).await
	}

	async fn start_as(mut command: Command, env: &[(&str, &Path)]) -> Self {
		let id = ConnId::generate();
		command
			.args(["real-agent", "--local", "--id", &id.to_string()])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit())
			.kill_on_drop(true);
		for (key, value) in env {
			command.env(key, value);
		}
		let mut agent = command.spawn().expect("the agent starts");
		let stdin = agent.stdin.take().expect("piped");
		let stdout = agent.stdout.take().expect("piped");
		let rpc = Rpc::<BifConfig>::new(Address::User);
		link::reach(&rpc, child_port(stdout, stdin), &Address::Agent(id))
			.await
			.expect("linked");
		Self {
			_agent: agent,
			rpc,
			id,
		}
	}

	fn address(&self) -> Address {
		Address::Agent(self.id)
	}

	fn pty(&self) -> PtyClient<BifConfig> {
		PtyClient::new(self.rpc.remote(self.address()))
	}

	async fn open_with(&self, spec: ShellSpec) -> (Shell, PipeStream) {
		open_on(&self.rpc, self.address(), spec).await
	}

	fn fs(&self) -> FsClient<BifConfig> {
		FsClient::new(self.rpc.remote(self.address()))
	}

	async fn scratch(&self) -> String {
		timeout(STEP, self.fs().mktemp_dir_raw())
			.await
			.expect("in time")
			.expect("a scratch directory")
			.get_and_leak()
			.into_string()
	}

	async fn read(&self, path: &str) -> Option<String> {
		let read = timeout(STEP, self.fs().read_file_tiny(path.into()))
			.await
			.expect("in time");
		read.ok()
			.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
	}

	async fn pid(&self, path: &str) -> i32 {
		timeout(STEP, async {
			loop {
				if let Some(text) = self.read(path).await
					&& let Ok(pid) = text.trim().parse()
				{
					return pid;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the pid was written")
	}

	async fn written(&self, path: &str) -> String {
		timeout(STEP, async {
			loop {
				if let Some(text) = self.read(path).await
					&& text.ends_with('\n')
				{
					return text;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{path} was not written"))
	}

	async fn stat(&self, pid: i32) -> Option<Stat> {
		let stat = self.read(&format!("/proc/{pid}/stat")).await?;
		let (_, rest) = stat.rsplit_once(')')?;
		let fields: Vec<&str> = rest.split_whitespace().collect();
		if fields.first() == Some(&"Z") {
			return None;
		}
		Some(Stat {
			ppid: fields.get(1)?.parse().ok()?,
			pgrp: fields.get(2)?.parse().ok()?,
			session: fields.get(3)?.parse().ok()?,
		})
	}

	async fn gone(&self, pid: i32) -> bool {
		timeout(STEP, async {
			while self.stat(pid).await.is_some() {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.is_ok()
	}

	async fn inner_agent(&self) -> (Address, Process) {
		let id = ConnId::generate();
		let remote = self.rpc.remote(self.address());
		let (stdin, stdin_accept) = remote.pipe("stdin").await.expect("offered");
		let (stdout, stdout_accept) = remote.pipe("stdout").await.expect("offered");
		let spec = SpawnSpec {
			program: "/proc/self/exe".to_owned(),
			args: ["real-agent", "--local", "--id", &id.to_string()]
				.map(str::to_owned)
				.to_vec(),
			env: vec![],
			env_clear: false,
			cwd: None,
			stdin: StdioSpec::Tunnel(stdin),
			stdout: StdioSpec::Tunnel(stdout),
			stderr: StderrSpec::Null,
		};
		let proc = timeout(STEP, LinkedClient::new(remote).spawn(spec))
			.await
			.expect("in time")
			.expect("spawned");
		let stdin = timeout(STEP, stdin_accept.accept())
			.await
			.expect("in time")
			.expect("accepted");
		let stdout = timeout(STEP, stdout_accept.accept())
			.await
			.expect("in time")
			.expect("accepted");
		let address = Address::Agent(id);
		link::reach(&self.rpc, child_port(stdout, stdin), &address)
			.await
			.expect("linked");
		(address, proc)
	}
}

async fn open_on(rpc: &Rpc<BifConfig>, agent: Address, spec: ShellSpec) -> (Shell, PipeStream) {
	let (tunnel, accept) = rpc
		.remote(agent.clone())
		.pipe("shell")
		.await
		.expect("offered");
	let shell = timeout(
		STEP,
		PtyClient::new(rpc.remote(agent)).open_shell_with(tunnel, spec),
	)
	.await
	.expect("in time")
	.expect("opened");
	let stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	(shell, stream)
}

fn sh(script: &str) -> ShellSpec {
	ShellSpec {
		program: Some("sh".to_owned()),
		args: vec!["-c".to_owned(), script.to_owned()],
		env: vec![],
		env_clear: false,
		cwd: None,
		term: "xterm-256color".to_owned(),
		cols: 80,
		rows: 24,
	}
}

async fn output(stream: &mut PipeStream) -> String {
	let mut out = Vec::new();
	timeout(STEP, stream.read_to_end(&mut out))
		.await
		.expect("the shell ended in time")
		.expect("read");
	String::from_utf8_lossy(&out).replace("\r\n", "\n")
}

async fn waited(shell: &Shell) -> Result<ExitStatus, shell::Error> {
	timeout(STEP, shell.wait()).await.expect("in time")
}

#[tokio::test]
async fn a_shell_runs_its_program_in_its_directory_with_its_environment() {
	let agent = StdioAgent::start(&[]).await;
	let dir = tempfile::tempdir().expect("tempdir");
	let mut spec = sh(r#"pwd -P; echo "greeting=$GREETING"; echo "term=$TERM"; tty"#);
	spec.cwd = Some(dir.path().to_str().expect("utf-8").into());
	spec.env = vec![EnvVar {
		key: "GREETING".to_owned(),
		value: "hello from the host".to_owned(),
	}];
	spec.term = "xterm-test".to_owned();
	let (_shell, mut stream) = agent.open_with(spec).await;
	let out = output(&mut stream).await;
	let lines: Vec<&str> = out.lines().collect();
	let real = dir.path().canonicalize().expect("canonical");
	assert_eq!(lines.first().copied(), real.to_str(), "{out}");
	assert!(lines.contains(&"greeting=hello from the host"), "{out}");
	assert!(lines.contains(&"term=xterm-test"), "{out}");
	assert!(lines.iter().any(|l| l.starts_with("/dev/pts/")), "{out}");
}

#[tokio::test]
async fn open_shell_runs_the_agents_shell_in_its_home() {
	let home = tempfile::tempdir().expect("tempdir");
	let shell = PathBuf::from("/bin/sh");
	let agent = StdioAgent::start(&[("HOME", home.path()), ("SHELL", &shell)]).await;
	let (tunnel, accept) = agent
		.rpc
		.remote(agent.address())
		.pipe("shell")
		.await
		.expect("offered");
	let _shell = timeout(
		STEP,
		agent
			.pty()
			.open_shell(tunnel, "xterm-256color".to_owned(), 80, 24),
	)
	.await
	.expect("in time")
	.expect("opened");
	let mut stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	stream
		.write_all(b"echo \"in=$(pwd -P)\"; exit\n")
		.await
		.expect("write");
	let out = output(&mut stream).await;
	let real = home.path().canonicalize().expect("canonical");
	let expected = format!("in={}\n", real.display());
	assert!(out.contains(&expected), "{out}");
}

#[tokio::test]
async fn a_resize_reaches_the_shell() {
	let agent = StdioAgent::start(&[]).await;
	let (shell, mut stream) = agent.open_with(sh("read line; stty size")).await;
	timeout(STEP, shell.resize(132, 50))
		.await
		.expect("in time")
		.expect("resized");
	stream.write_all(b"go\n").await.expect("write");
	let out = output(&mut stream).await;
	assert!(out.lines().any(|l| l == "50 132"), "{out}");
}

#[tokio::test]
async fn a_shell_that_cannot_start_is_reported() {
	let agent = StdioAgent::start(&[]).await;
	let (tunnel, _accept) = agent
		.rpc
		.remote(agent.address())
		.pipe("shell")
		.await
		.expect("offered");
	let mut spec = sh("");
	spec.program = Some("/nonexistent/remowt-shell".to_owned());
	let opened = timeout(STEP, agent.pty().open_shell_with(tunnel, spec))
		.await
		.expect("in time");
	match opened {
		Err(PtyError::SpawnFailed(SpawnFailed { message })) => {
			assert!(message.contains("/nonexistent/remowt-shell"), "{message}")
		}
		other => panic!("expected a spawn error, got {other:?}"),
	}
}

#[tokio::test]
async fn a_quiet_shell_and_its_group_end_when_the_client_goes() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script = format!("echo $$ > {dir}/shell; sleep 600 & echo $! > {dir}/child; wait");
	let (_shell, stream) = agent.open_with(sh(&script)).await;
	let shell = agent.pid(&format!("{dir}/shell")).await;
	let child = agent.pid(&format!("{dir}/child")).await;
	assert!(agent.stat(shell).await.is_some() && agent.stat(child).await.is_some());
	drop(stream);
	assert!(agent.gone(shell).await, "the shell outlived its client");
	assert!(
		agent.gone(child).await,
		"the shell's child outlived its client"
	);
}

#[tokio::test]
async fn a_bash_background_job_ends_with_its_client() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let mut spec = sh("");
	spec.program = Some("bash".to_owned());
	spec.args = ["--norc", "--noprofile", "-i"].map(str::to_owned).to_vec();
	let (_shell, mut stream) = agent.open_with(spec).await;
	let line = format!("sleep 600 & echo $! > {dir}/job; echo $$ > {dir}/shell\n");
	stream.write_all(line.as_bytes()).await.expect("write");
	let shell = agent.pid(&format!("{dir}/shell")).await;
	let job = agent.pid(&format!("{dir}/job")).await;
	let (shell_stat, job_stat) = (
		agent.stat(shell).await.expect("the shell runs"),
		agent.stat(job).await.expect("the job runs"),
	);
	assert_ne!(
		job_stat.pgrp, shell_stat.pgrp,
		"the job has a group of its own"
	);
	drop(stream);
	assert!(agent.gone(shell).await, "the shell outlived its client");
	assert!(
		agent.gone(job).await,
		"the background job outlived the client"
	);
}

#[tokio::test]
async fn a_setsid_program_ends_with_its_client() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script = format!(
		"setsid sh -c 'echo $$ > {dir}/daemon; exec sleep 600' & echo $$ > {dir}/shell; wait"
	);
	let (_shell, stream) = agent.open_with(sh(&script)).await;
	let shell = agent.pid(&format!("{dir}/shell")).await;
	let daemon = agent.pid(&format!("{dir}/daemon")).await;
	let (shell_stat, daemon_stat) = (
		agent.stat(shell).await.expect("the shell runs"),
		agent.stat(daemon).await.expect("the daemon runs"),
	);
	assert_ne!(
		daemon_stat.session, shell_stat.session,
		"the daemon left the session"
	);
	drop(stream);
	assert!(agent.gone(shell).await, "the shell outlived its client");
	assert!(
		agent.gone(daemon).await,
		"the setsid program outlived the client"
	);
}

#[tokio::test]
async fn a_double_forked_orphan_is_adopted_by_the_guard_and_ends_with_its_client() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script = format!(
		"(sh -c 'echo $$ > {dir}/orphan; exec sleep 600' &); echo $$ > {dir}/shell; exec sleep 600"
	);
	let (_shell, stream) = agent.open_with(sh(&script)).await;
	let shell = agent.pid(&format!("{dir}/shell")).await;
	let orphan = agent.pid(&format!("{dir}/orphan")).await;
	let guard = agent.stat(shell).await.expect("the shell runs").ppid;
	let adopted = timeout(STEP, async {
		loop {
			if agent.stat(orphan).await.is_some_and(|s| s.ppid == guard) {
				return;
			}
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await;
	assert!(
		adopted.is_ok(),
		"the orphan was not adopted by the shell's guard"
	);
	drop(stream);
	assert!(agent.gone(shell).await, "the shell outlived its client");
	assert!(agent.gone(orphan).await, "the orphan outlived the client");
	assert!(agent.gone(guard).await, "the guard outlived the client");
}

#[tokio::test]
async fn the_shells_tree_ends_when_its_agent_is_killed() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let (inner, proc) = agent.inner_agent().await;
	let script = format!(
		"setsid sh -c 'echo $$ > {dir}/daemon; exec sleep 600' & echo $$ > {dir}/shell; exec sleep 600"
	);
	let (_shell, _stream) = open_on(&agent.rpc, inner, sh(&script)).await;
	let shell = agent.pid(&format!("{dir}/shell")).await;
	let daemon = agent.pid(&format!("{dir}/daemon")).await;
	let guard = agent.stat(shell).await.expect("the shell runs").ppid;
	timeout(STEP, proc.kill(9))
		.await
		.expect("in time")
		.expect("killed");
	assert_eq!(
		timeout(STEP, proc.wait())
			.await
			.expect("in time")
			.expect("waited"),
		ExitStatus::Signal(9)
	);
	assert!(agent.gone(shell).await, "the shell outlived its agent");
	assert!(
		agent.gone(daemon).await,
		"the setsid program outlived its agent"
	);
	assert!(agent.gone(guard).await, "the guard outlived its agent");
}

#[tokio::test]
async fn the_exit_code_is_reported_after_the_shell_ended() {
	let agent = StdioAgent::start(&[]).await;
	let (shell, mut stream) = agent.open_with(sh("echo bye; exit 3")).await;
	let out = output(&mut stream).await;
	assert_eq!(out, "bye\n");
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Code(3));
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Code(3));
	let resized = timeout(STEP, shell.resize(100, 40)).await.expect("in time");
	assert!(matches!(resized, Err(shell::Error::ShellEnded(_))));
}

#[tokio::test]
async fn a_shell_that_exits_keeps_its_code_and_takes_its_leftovers_along() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script =
		format!("setsid sh -c 'echo $$ > {dir}/daemon; exec sleep 600' & read line; exit 7");
	let (shell, mut stream) = agent.open_with(sh(&script)).await;
	let daemon = agent.pid(&format!("{dir}/daemon")).await;
	stream.write_all(b"go\n").await.expect("write");
	let _ = output(&mut stream).await;
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Code(7));
	assert!(
		agent.gone(daemon).await,
		"the setsid program outlived the shell"
	);
}

#[tokio::test]
async fn a_shell_ended_by_a_signal_reports_it() {
	let agent = StdioAgent::start(&[]).await;
	let (shell, mut stream) = agent.open_with(sh("kill -TERM $$")).await;
	let _ = output(&mut stream).await;
	assert_eq!(
		waited(&shell).await.expect("waited"),
		ExitStatus::Signal(15)
	);
}

#[tokio::test]
async fn a_wait_made_while_the_shell_runs_answers_when_it_exits() {
	let agent = StdioAgent::start(&[]).await;
	let (shell, mut stream) = agent.open_with(sh("read line; exit 4")).await;
	let waiting = {
		let shell = shell.clone();
		tokio::spawn(async move { shell.wait().await })
	};
	sleep(Duration::from_millis(200)).await;
	assert!(!waiting.is_finished());
	stream.write_all(b"go\n").await.expect("write");
	let _ = output(&mut stream).await;
	let status = timeout(STEP, waiting)
		.await
		.expect("in time")
		.expect("joined");
	assert_eq!(status.expect("waited"), ExitStatus::Code(4));
}

#[tokio::test]
async fn a_shell_ended_by_its_leaving_client_reports_sighup() {
	let agent = StdioAgent::start(&[]).await;
	let (shell, stream) = agent.open_with(sh("exec sleep 600")).await;
	drop(stream);
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Signal(1));
}

const CLEANUP: &str = "sleep 0.5; head -c 300000 /dev/zero | tr '\\0' x; echo cleaned";

#[tokio::test]
async fn a_program_cleans_up_when_its_client_goes() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script = format!(
		"trap '{CLEANUP} > {dir}/cleaned; exit 5' HUP; echo $$ > {dir}/shell; while :; do sleep 0.1; done"
	);
	let (shell, stream) = agent.open_with(sh(&script)).await;
	agent.pid(&format!("{dir}/shell")).await;
	drop(stream);
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Code(5));
	assert_eq!(agent.written(&format!("{dir}/cleaned")).await, "cleaned\n");
}

#[tokio::test]
async fn a_program_cleans_up_when_its_shell_is_released() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script = format!(
		"trap '{CLEANUP} > {dir}/cleaned; exit 5' HUP; echo $$ > {dir}/shell; while :; do sleep 0.1; done"
	);
	let (shell, _stream) = agent.open_with(sh(&script)).await;
	let pid = agent.pid(&format!("{dir}/shell")).await;
	drop(shell);
	assert!(agent.gone(pid).await, "the released shell survived");
	assert_eq!(agent.written(&format!("{dir}/cleaned")).await, "cleaned\n");
}

#[tokio::test]
async fn a_program_cleans_up_when_its_agent_is_killed() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let (inner, proc) = agent.inner_agent().await;
	let script = format!(
		"trap 'sleep 0.5; echo cleaned > {dir}/cleaned; exit' HUP; echo $$ > {dir}/shell; while :; do sleep 0.1; done"
	);
	let (_shell, _stream) = open_on(&agent.rpc, inner, sh(&script)).await;
	agent.pid(&format!("{dir}/shell")).await;
	timeout(STEP, proc.kill(9))
		.await
		.expect("in time")
		.expect("killed");
	assert_eq!(agent.written(&format!("{dir}/cleaned")).await, "cleaned\n");
}

#[tokio::test]
async fn a_program_is_told_once_while_its_shell_waits_for_it() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let program = format!(
		"trap \"echo told >> {dir}/told\" HUP; echo \\$\\$ > {dir}/program; \
		i=0; while [ \\$i -lt 10 ]; do sleep 0.1; [ -e {dir}/told ] && i=\\$((i + 1)); done"
	);
	let script = format!("trap 'echo done > {dir}/done; exit 6' HUP; sh -c '{program}'; exit 7")
		.replace("\\$", "$");
	let (shell, stream) = agent.open_with(sh(&script)).await;
	agent.pid(&format!("{dir}/program")).await;
	drop(stream);
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Code(6));
	assert_eq!(agent.written(&format!("{dir}/done")).await, "done\n");
	assert_eq!(agent.written(&format!("{dir}/told")).await, "told\n");
}

#[tokio::test]
async fn a_program_that_ignores_sighup_is_killed_after_a_while() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script = format!("trap '' HUP; echo $$ > {dir}/shell; exec sleep 600");
	let (shell, stream) = agent.open_with(sh(&script)).await;
	agent.pid(&format!("{dir}/shell")).await;
	drop(stream);
	sleep(Duration::from_secs(2)).await;
	let waiting = {
		let shell = shell.clone();
		tokio::spawn(async move { shell.wait().await })
	};
	sleep(Duration::from_secs(1)).await;
	assert!(!waiting.is_finished(), "it got no time to end by itself");
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Signal(9));
}

#[tokio::test]
async fn a_background_job_cleans_up_after_its_shell_exited() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let job = format!(
		"trap \"sleep 0.5; echo cleaned > {dir}/cleaned; exit\" HUP; echo $$ > {dir}/job; \
		while :; do sleep 0.1; done"
	);
	let script = format!("setsid sh -c '{job}' & read line; exit 7");
	let (shell, mut stream) = agent.open_with(sh(&script)).await;
	let job = agent.pid(&format!("{dir}/job")).await;
	stream.write_all(b"go\n").await.expect("write");
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Code(7));
	assert!(
		agent.stat(job).await.is_none(),
		"the job outlived the shell"
	);
	assert_eq!(agent.written(&format!("{dir}/cleaned")).await, "cleaned\n");
}

#[tokio::test]
async fn a_stopped_program_ends_at_once_with_its_client() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let script = format!("echo $$ > {dir}/shell; kill -STOP $$; sleep 600");
	let (shell, stream) = agent.open_with(sh(&script)).await;
	agent.pid(&format!("{dir}/shell")).await;
	sleep(Duration::from_millis(200)).await;
	drop(stream);
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Signal(1));
}

#[tokio::test]
async fn a_shell_hangs_up_though_its_agent_ignores_sighup() {
	let mut ignoring = Command::new("sh");
	ignoring
		.args(["-c", "trap '' HUP; exec \"$0\" \"$@\""])
		.arg(agent_binary());
	let agent = StdioAgent::start_as(ignoring, &[]).await;
	let (shell, stream) = agent.open_with(sh("exec sleep 600")).await;
	drop(stream);
	assert_eq!(waited(&shell).await.expect("waited"), ExitStatus::Signal(1));
}

#[tokio::test]
async fn a_shell_with_a_cleared_environment_has_only_its_own_variables() {
	let agent = StdioAgent::start(&[("REMOWT_TEST_INHERITED", Path::new("yes"))]).await;
	let env = std::env::var_os("PATH")
		.and_then(|path| {
			std::env::split_paths(&path)
				.map(|dir| dir.join("env"))
				.find(|p| p.exists())
		})
		.expect("env is on PATH");
	let mut spec = sh("");
	spec.program = Some(env.to_str().expect("utf-8").to_owned());
	spec.args = vec![];
	spec.env = vec![EnvVar {
		key: "GREETING".to_owned(),
		value: "hello".to_owned(),
	}];
	let (_shell, mut stream) = agent.open_with(spec.clone()).await;
	let inherited = output(&mut stream).await;
	assert!(
		inherited.contains("REMOWT_TEST_INHERITED=yes\n"),
		"{inherited}"
	);

	spec.env_clear = true;
	let (_shell, mut stream) = agent.open_with(spec).await;
	let out = output(&mut stream).await;
	let mut lines: Vec<&str> = out.lines().collect();
	lines.sort_unstable();
	assert_eq!(lines, ["GREETING=hello", "TERM=xterm-256color"]);
}

#[tokio::test]
async fn a_released_shell_ends_while_its_stream_stays() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let (shell, mut stream) = agent
		.open_with(sh(&format!("echo $$ > {dir}/shell; exec sleep 600")))
		.await;
	let pid = agent.pid(&format!("{dir}/shell")).await;
	drop(shell);
	assert!(agent.gone(pid).await, "the released shell survived");
	let _ = output(&mut stream).await;
}

#[tokio::test]
async fn a_shell_names_the_program_in_front_and_its_directory() {
	let agent = StdioAgent::start(&[]).await;
	let dir = agent.scratch().await;
	let mut spec = sh("");
	spec.program = Some("bash".to_owned());
	spec.args = ["--norc", "--noprofile", "-i"].map(str::to_owned).to_vec();
	spec.cwd = Some(dir.clone().into());
	let (shell, mut stream) = agent.open_with(spec).await;
	let front = |program: &'static str, cwd: String| {
		let shell = shell.clone();
		async move {
			let mut last = None;
			for _ in 0..500 {
				let front = timeout(STEP, shell.foreground())
					.await
					.expect("in time")
					.expect("asked");
				let found = (front.program.clone(), front.cwd.clone());
				if found == (Some(program.to_owned()), Some(cwd.clone().into())) {
					return;
				}
				last = Some(front);
				sleep(Duration::from_millis(20)).await;
			}
			panic!("{program} in {cwd} is not in front: {last:?}");
		}
	};
	front("bash", dir.clone()).await;
	stream
		.write_all(b"mkdir sub; cd sub; sleep 600 &\n")
		.await
		.expect("write");
	front("bash", format!("{dir}/sub")).await;
	stream
		.write_all(b"cd ..; sleep 500\n")
		.await
		.expect("write");
	front("sleep", dir).await;
	stream.write_all(b"\x03exit\n").await.expect("write");
	let _ = output(&mut stream).await;
	waited(&shell).await.expect("waited");
	let after = timeout(STEP, shell.foreground()).await.expect("in time");
	assert!(matches!(after, Err(shell::Error::ShellEnded(_))));
}
