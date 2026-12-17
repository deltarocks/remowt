#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::RpcError;
use bifrostlink::{Rpc, Rtt};
use remowt_endpoints::fs::FsClient;
use remowt_endpoints::subprocess::{
	DetachedClient, DetachedOutput, DetachedSpec, ExitStatus, LinkedClient, ProcId, Process,
	SpawnSpec, StderrSpec, StdioSpec,
};
use remowt_link_shared::generated::remowt::subprocess::{detached, process};
use remowt_link_shared::port::child_port;
use remowt_link_shared::session_cookie::SessionCookie;
use remowt_link_shared::{Address, BifConfig, ConnId};
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const STEP: Duration = Duration::from_secs(20);

fn agent_binary() -> PathBuf {
	std::env::var_os("REMOWT_TEST_AGENT")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_remowt-agent")))
}

fn alive(pid: u32) -> bool {
	match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
		Ok(stat) => stat
			.rsplit_once(')')
			.is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z')),
		Err(_) => false,
	}
}

async fn gone(pid: u32) -> bool {
	timeout(STEP, async {
		while alive(pid) {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.is_ok()
}

async fn read_pid(path: &Path) -> u32 {
	timeout(STEP, async {
		loop {
			if let Ok(text) = std::fs::read_to_string(path)
				&& let Ok(pid) = text.trim().parse()
			{
				return pid;
			}
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the child wrote its pid")
}

fn kill(pid: u32) {
	let _ = std::process::Command::new("kill")
		.args(["-9", &pid.to_string()])
		.status();
}

fn spec(script: String) -> SpawnSpec {
	SpawnSpec {
		program: "sh".to_owned(),
		args: vec!["-c".to_owned(), script],
		env: vec![],
		env_clear: false,
		cwd: None,
		stdin: StdioSpec::Null,
		stdout: StdioSpec::Null,
		stderr: StderrSpec::Null,
	}
}

fn detached_spec(script: String, stdout: DetachedOutput) -> DetachedSpec {
	DetachedSpec {
		program: "sh".to_owned(),
		args: vec!["-c".to_owned(), script],
		env: vec![],
		env_clear: false,
		cwd: None,
		stdout,
		stderr: DetachedOutput::Null,
	}
}

fn family(dir: &Path) -> String {
	format!(
		"echo $$ > {dir}/child; sleep 600 & echo $! > {dir}/grandchild; wait",
		dir = dir.display()
	)
}

struct StdioAgent {
	agent: Child,
	rpc: Rpc<BifConfig>,
	id: ConnId,
}

impl StdioAgent {
	fn linked(&self) -> LinkedClient<BifConfig> {
		LinkedClient::new(self.rpc.remote(Address::Agent(self.id)))
	}

	fn detached(&self) -> DetachedClient<BifConfig> {
		DetachedClient::new(self.rpc.remote(Address::Agent(self.id)))
	}
}

fn over_stdio() -> StdioAgent {
	let id = ConnId::generate();
	let mut agent = Command::new(agent_binary())
		.args(["real-agent", "--local", "--id", &id.to_string()])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit())
		.kill_on_drop(true)
		.spawn()
		.expect("the agent starts");
	let stdin = agent.stdin.take().expect("piped");
	let stdout = agent.stdout.take().expect("piped");
	let rpc = Rpc::<BifConfig>::new(Address::User);
	rpc.add_direct(Address::Agent(id), child_port(stdout, stdin), Rtt(0))
		.expect("fresh link");
	StdioAgent { agent, rpc, id }
}

struct ListenAgent {
	agent: Child,
	socket: PathBuf,
	cookie: SessionCookie,
	id: ConnId,
	_dir: tempfile::TempDir,
}

impl ListenAgent {
	fn start() -> Self {
		let dir = tempfile::tempdir().expect("tempdir");
		let socket = dir.path().join("agent.sock");
		let cookie = SessionCookie::generate();
		let id = ConnId::generate();
		let agent = Command::new(agent_binary())
			.args(["real-agent", "--local", "--id", &id.to_string(), "--listen"])
			.arg(&socket)
			.args(["--cookie-hash", &cookie.hash_hex()])
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::inherit())
			.kill_on_drop(true)
			.spawn()
			.expect("the agent starts");
		Self {
			agent,
			socket,
			cookie,
			id,
			_dir: dir,
		}
	}

	fn address(&self) -> Address {
		Address::Agent(self.id)
	}

	async fn attach(&self, rpc: &Rpc<BifConfig>) {
		let mut stream = timeout(STEP, async {
			loop {
				if let Ok(stream) = UnixStream::connect(&self.socket).await {
					return stream;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the agent listens");
		self.cookie.present(&mut stream).await.expect("admitted");
		let (reader, writer) = stream.into_split();
		rpc.add_direct(self.address(), child_port(reader, writer), Rtt(0))
			.expect("fresh link");
		timeout(STEP, rpc.wait_for_connection_to(self.address()))
			.await
			.expect("in time")
			.unwrap_or_else(|_| panic!("no route"));
	}

	fn detach(&self, rpc: &Rpc<BifConfig>) {
		rpc.remove_direct(self.address());
	}

	fn linked(&self, rpc: &Rpc<BifConfig>) -> LinkedClient<BifConfig> {
		LinkedClient::new(rpc.remote(self.address()))
	}

	fn detached(&self, rpc: &Rpc<BifConfig>) -> DetachedClient<BifConfig> {
		DetachedClient::new(rpc.remote(self.address()))
	}
}

async fn spawn(client: &LinkedClient<BifConfig>, spec: SpawnSpec) -> Process {
	timeout(STEP, client.spawn(spec))
		.await
		.expect("in time")
		.expect("spawned")
}

async fn spawn_detached(client: &DetachedClient<BifConfig>, spec: DetachedSpec) -> ProcId {
	timeout(STEP, client.spawn(spec))
		.await
		.expect("in time")
		.expect("spawned")
}

async fn waited(process: &Process) -> ExitStatus {
	timeout(STEP, process.wait())
		.await
		.expect("in time")
		.expect("waited")
}

#[tokio::test]
async fn a_link_child_and_its_group_die_when_the_link_closes() {
	let dir = tempfile::tempdir().expect("tempdir");
	let StdioAgent { mut agent, rpc, id } = over_stdio();
	let linked = LinkedClient::<BifConfig>::new(rpc.remote(Address::Agent(id)));
	let _process = spawn(&linked, spec(family(dir.path()))).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;
	assert!(alive(child) && alive(grandchild));

	rpc.remove_direct(Address::Agent(id));
	let exited = timeout(STEP, agent.wait()).await.expect("the agent exits");
	assert!(exited.is_ok());
	assert!(gone(child).await, "the link child survived");
	assert!(gone(grandchild).await, "the link grandchild survived");
}

#[tokio::test]
async fn a_released_link_child_and_its_group_die_while_the_link_stays() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut agent = over_stdio();
	let process = spawn(&agent.linked(), spec(family(dir.path()))).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;

	drop(process);
	assert!(gone(child).await, "the released child survived");
	assert!(gone(grandchild).await, "the released grandchild survived");
	assert!(agent.agent.try_wait().expect("status").is_none());
	let next = spawn(&agent.linked(), spec("exit 2".to_owned())).await;
	assert_eq!(waited(&next).await, ExitStatus::Code(2));
}

#[tokio::test]
async fn a_detached_child_outlives_the_link() {
	let dir = tempfile::tempdir().expect("tempdir");
	let StdioAgent { mut agent, rpc, id } = over_stdio();
	let detached = DetachedClient::<BifConfig>::new(rpc.remote(Address::Agent(id)));
	spawn_detached(
		&detached,
		detached_spec(family(dir.path()), DetachedOutput::Null),
	)
	.await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;

	rpc.remove_direct(Address::Agent(id));
	let _ = timeout(STEP, agent.wait()).await.expect("the agent exits");
	sleep(Duration::from_millis(300)).await;
	let survived = (alive(child), alive(grandchild));
	kill(child);
	kill(grandchild);
	assert_eq!(survived, (true, true));
}

#[tokio::test]
async fn the_exit_code_or_signal_is_reported() {
	let agent = over_stdio();
	let three = spawn(&agent.linked(), spec("exit 3".to_owned())).await;
	assert_eq!(waited(&three).await, ExitStatus::Code(3));
	assert_eq!(waited(&three).await, ExitStatus::Code(3));
	let killed = spawn(&agent.linked(), spec("kill -9 $$".to_owned())).await;
	assert_eq!(waited(&killed).await, ExitStatus::Signal(9));

	let detached = agent.detached();
	let four = spawn_detached(
		&detached,
		detached_spec("exit 4".to_owned(), DetachedOutput::Null),
	)
	.await;
	let status = timeout(STEP, detached.wait(four))
		.await
		.expect("in time")
		.expect("waited");
	assert_eq!(status, ExitStatus::Code(4));
	let status = timeout(STEP, detached.status(four))
		.await
		.expect("in time")
		.expect("answered");
	assert_eq!(status, Some(ExitStatus::Code(4)));
}

#[tokio::test]
async fn a_link_child_is_killed_through_its_handle() {
	let agent = over_stdio();
	let process = spawn(&agent.linked(), spec("exec sleep 600".to_owned())).await;
	timeout(STEP, process.kill(15))
		.await
		.expect("in time")
		.expect("killed");
	assert_eq!(waited(&process).await, ExitStatus::Signal(15));
	timeout(STEP, process.kill(9))
		.await
		.expect("in time")
		.expect("a kill after the exit does nothing");
}

#[tokio::test]
async fn a_killed_agent_takes_its_link_child_but_not_the_grandchild() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut agent = over_stdio();
	let _process = spawn(&agent.linked(), spec(family(dir.path()))).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;

	agent.agent.start_kill().expect("kill the agent");
	let _ = agent.agent.wait().await;
	assert!(gone(child).await, "the link child outlived a killed agent");
	sleep(Duration::from_millis(300)).await;
	let grandchild_survived = alive(grandchild);
	kill(grandchild);
	eprintln!("after the agent was killed the grandchild survived: {grandchild_survived}");
}

#[tokio::test]
async fn under_listen_a_link_child_dies_at_disconnect_and_its_handle_is_then_unknown() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut agent = ListenAgent::start();
	let rpc = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&rpc).await;
	let process = spawn(&agent.linked(&rpc), spec(family(dir.path()))).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;
	agent.detach(&rpc);
	assert!(gone(child).await, "the link child outlived the disconnect");
	assert!(
		gone(grandchild).await,
		"the link grandchild outlived the disconnect"
	);
	assert!(
		agent.agent.try_wait().expect("status").is_none(),
		"the agent exited"
	);

	agent.attach(&rpc).await;
	let stale = timeout(STEP, process.wait()).await.expect("in time");
	assert!(
		matches!(
			stale,
			Err(process::Error::Rpc(
				RpcError::Disconnected | RpcError::UnknownCapability
			))
		),
		"{stale:?}"
	);
	let five = spawn(&agent.linked(&rpc), spec("exit 5".to_owned())).await;
	assert_eq!(waited(&five).await, ExitStatus::Code(5));
}

#[tokio::test]
async fn under_listen_a_detached_child_survives_a_reconnect_and_is_found_again() {
	let dir = tempfile::tempdir().expect("tempdir");
	let agent = ListenAgent::start();
	let first = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&first).await;
	let id = spawn_detached(
		&agent.detached(&first),
		detached_spec(
			format!("echo $$ > {}/child; exec sleep 600", dir.path().display()),
			DetachedOutput::Null,
		),
	)
	.await;
	let child = read_pid(&dir.path().join("child")).await;
	agent.detach(&first);
	sleep(Duration::from_millis(300)).await;
	assert!(alive(child), "the detached child died with the link");

	let second = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&second).await;
	let detached = agent.detached(&second);
	let listed = timeout(STEP, detached.list())
		.await
		.expect("in time")
		.expect("listed");
	let found = listed
		.iter()
		.find(|p| p.id == id)
		.expect("the detached child is listed");
	assert_eq!((found.pid, &found.status), (child, &None));
	assert_eq!(found.program, "sh");
	let status = timeout(STEP, detached.status(id))
		.await
		.expect("in time")
		.expect("answered");
	assert_eq!(status, None);
	timeout(STEP, detached.kill(id, 9))
		.await
		.expect("in time")
		.expect("killed");
	let status = timeout(STEP, detached.wait(id))
		.await
		.expect("in time")
		.expect("waited");
	assert_eq!(status, ExitStatus::Signal(9));
	assert!(gone(child).await);
}

#[tokio::test]
async fn under_listen_a_detached_childs_fifo_is_read_after_a_reconnect() {
	let dir = tempfile::tempdir().expect("tempdir");
	let fifo = dir.path().join("out");
	assert!(
		std::process::Command::new("mkfifo")
			.arg(&fifo)
			.status()
			.expect("mkfifo runs")
			.success()
	);
	let fifo = camino::Utf8PathBuf::try_from(fifo).expect("utf8");
	let agent = ListenAgent::start();
	let first = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&first).await;
	let id = spawn_detached(
		&agent.detached(&first),
		detached_spec(
			"echo hello-from-the-fifo; exec sleep 600".to_owned(),
			DetachedOutput::Path(fifo.clone()),
		),
	)
	.await;
	agent.detach(&first);
	sleep(Duration::from_millis(300)).await;

	let second = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&second).await;
	let (pipe, accept) = second
		.remote(agent.address())
		.pipe("fifo")
		.await
		.expect("offered");
	let mut reader = spec(format!("head -n 1 {fifo}"));
	reader.stdout = StdioSpec::Tunnel(pipe);
	let head = spawn(&agent.linked(&second), reader).await;
	let mut stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	let mut out = String::new();
	timeout(STEP, stream.read_to_string(&mut out))
		.await
		.expect("in time")
		.expect("read");
	assert_eq!(out, "hello-from-the-fifo\n");
	assert_eq!(waited(&head).await, ExitStatus::Code(0));
	let detached = agent.detached(&second);
	timeout(STEP, detached.kill(id, 9))
		.await
		.expect("in time")
		.expect("killed");
}

#[tokio::test]
async fn an_unknown_detached_id_is_refused() {
	let agent = over_stdio();
	let detached = agent.detached();
	let wait = timeout(STEP, detached.wait(41)).await.expect("in time");
	assert!(
		matches!(wait, Err(detached::Error::NoSuchProcess(_))),
		"{wait:?}"
	);
	let kill = timeout(STEP, detached.kill(41, 9)).await.expect("in time");
	assert!(
		matches!(kill, Err(detached::Error::NoSuchProcess(_))),
		"{kill:?}"
	);
}

#[tokio::test]
async fn a_released_temp_dir_is_removed() {
	let agent = over_stdio();
	let fs = FsClient::<BifConfig>::new(agent.rpc.remote(Address::Agent(agent.id)));
	let dir = timeout(STEP, fs.mktemp_dir())
		.await
		.expect("in time")
		.expect("made");
	let path = PathBuf::from(dir.as_str());
	std::fs::write(path.join("inside"), "x").expect("write");
	assert!(path.is_dir());
	drop(dir);
	timeout(STEP, async {
		while path.exists() {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the released temp dir was removed");
	assert!(agent.agent.id().is_some(), "the agent is still running");
}
