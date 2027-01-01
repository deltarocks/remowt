#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::RpcError;
use bifrostlink::hello::Methods;
use bifrostlink::{Rpc, Rtt};
use remowt_endpoints::forward::{ForwardClient, unix_listener};
use remowt_endpoints::fs::FsClient;
use remowt_endpoints::pty::{PtyClient, ShellSpec};
use remowt_endpoints::subprocess::{
	DetachedClient, DetachedOutput, DetachedSpec, ExitStatus, LinkedClient, ProcId, Process,
	SpawnSpec, StderrSpec, StdioSpec,
};
use remowt_link_shared::generated::remowt::pty::shell;
use remowt_link_shared::generated::remowt::subprocess::{detached, process};
use remowt_link_shared::link::{self, Initiator, KeyPair, PublicKey};
use remowt_link_shared::port::child_port;
use remowt_link_shared::{Address, BifConfig, ConnId, socket};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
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

async fn over_stdio() -> StdioAgent {
	over_stdio_by(Command::new(agent_binary())).await
}

async fn over_stdio_by(mut command: Command) -> StdioAgent {
	let id = ConnId::generate();
	let mut agent = command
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
	link::reach(&rpc, child_port(stdout, stdin), &Address::Agent(id))
		.await
		.expect("linked");
	StdioAgent { agent, rpc, id }
}

struct DeepTmp {
	_dir: tempfile::TempDir,
	path: PathBuf,
}

impl DeepTmp {
	fn new() -> Self {
		let dir = socket::private_dir("remowt-test.").expect("created");
		let path = dir.path().join("t".repeat(120));
		std::fs::create_dir(&path).expect("created");
		Self { _dir: dir, path }
	}
}

async fn sockets_work_outside(tmp: &Path, runtime: Option<&Path>) {
	let mut command = Command::new(agent_binary());
	command.env("TMPDIR", tmp);
	match runtime {
		Some(runtime) => command.env("XDG_RUNTIME_DIR", runtime),
		None => command.env_remove("XDG_RUNTIME_DIR"),
	};
	let mut agent = over_stdio_by(command).await;
	let base = runtime.unwrap_or(Path::new("/tmp"));

	let said = tmp.join("said");
	let script = format!("printf %s \"$REMOWT_AGENT_SOCKET\" > {}", said.display());
	let shell = spawn(&agent.linked(), spec(script)).await;
	assert_eq!(waited(&shell).await, ExitStatus::Code(0));
	let gateway = PathBuf::from(std::fs::read_to_string(&said).expect("said"));
	let helpers = gateway.parent().expect("in a directory");
	assert_eq!(helpers.parent(), Some(base));
	assert_eq!(mode(helpers), 0o700);
	timeout(STEP, async {
		while UnixStream::connect(&gateway).await.is_err() {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the gateway listens");

	let remote = agent.rpc.remote(Address::Agent(agent.id));
	let dir = FsClient::<BifConfig>::new(remote.clone())
		.temp_dir()
		.await
		.expect("created");
	let path = dir.path().await.expect("path");
	assert_eq!(path.parent().map(|dir| dir.as_std_path()), Some(base));
	assert_eq!(mode(path.as_std_path()), 0o700);
	let listener = ForwardClient::<BifConfig>::new(remote)
		.listen_unix(path.join("socket").to_string())
		.await
		.expect("listening");
	drop((listener, dir));

	agent.rpc.remove_direct(Address::Agent(agent.id));
	timeout(STEP, agent.agent.wait())
		.await
		.expect("the agent ends")
		.expect("waited");
	assert!(!helpers.exists());
}

fn mode(path: &Path) -> u32 {
	use std::os::unix::fs::PermissionsExt as _;
	let meta = std::fs::metadata(path).expect("exists");
	meta.permissions().mode() & 0o777
}

struct ListenAgent {
	agent: Child,
	socket: PathBuf,
	key: KeyPair,
	agent_key: PublicKey,
	id: ConnId,
	_dir: tempfile::TempDir,
}

impl ListenAgent {
	async fn start() -> Self {
		Self::waiting(60).await
	}

	async fn waiting(grace: u64) -> Self {
		Self::logging_to(grace, Stdio::inherit()).await
	}

	async fn logging_to(grace: u64, stderr: Stdio) -> Self {
		let dir = socket::private_dir("remowt-test.").expect("tempdir");
		let socket = dir.path().join("agent.sock");
		let key = KeyPair::generate();
		let id = ConnId::generate();
		let mut agent = Command::new(agent_binary())
			.args(["real-agent", "--local", "--id", &id.to_string(), "--listen"])
			.arg(&socket)
			.args(["--client-key", &link::key_to_hex(&key.public())])
			.args(["--grace", &grace.to_string()])
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(stderr)
			.kill_on_drop(true)
			.spawn()
			.expect("the agent starts");
		let said = agent.stdout.as_mut().expect("piped");
		let agent_key = timeout(STEP, link::read_key(said))
			.await
			.expect("in time")
			.expect("a key");
		Self {
			agent,
			socket,
			key,
			agent_key,
			id,
			_dir: dir,
		}
	}

	fn address(&self) -> Address {
		Address::Agent(self.id)
	}

	async fn attach(&self, rpc: &Rpc<BifConfig>) {
		let stream = UnixStream::connect(&self.socket)
			.await
			.expect("the agent listens");
		let (reader, writer) = stream.into_split();
		let methods = Methods::new().method(Initiator::new(self.key.clone(), self.agent_key));
		let port = child_port(reader, writer);
		let link = link::connect(port, &methods, &Address::User, &self.address()).await;
		rpc.add_link(link.expect("linked"), Rtt(0))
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
	let StdioAgent { mut agent, rpc, id } = over_stdio().await;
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
	let mut agent = over_stdio().await;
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
	let StdioAgent { mut agent, rpc, id } = over_stdio().await;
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
	let agent = over_stdio().await;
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
	let agent = over_stdio().await;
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
	let mut agent = over_stdio().await;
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
async fn under_listen_a_link_child_dies_when_its_client_stays_away() {
	let dir = tempfile::tempdir().expect("tempdir");
	let mut agent = ListenAgent::waiting(1).await;
	let rpc = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&rpc).await;
	let process = spawn(&agent.linked(&rpc), spec(family(dir.path()))).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;
	agent.detach(&rpc);
	assert!(
		gone(child).await,
		"the link child outlived the grace period"
	);
	assert!(
		gone(grandchild).await,
		"the link grandchild outlived the grace period"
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

/// The ssh session that started the agent has its stderr, and can end long before it.
#[tokio::test]
async fn under_listen_the_agent_outlives_whoever_reads_its_log() {
	let mut agent = ListenAgent::logging_to(60, Stdio::piped()).await;
	drop(agent.agent.stderr.take());
	for _ in 0..2 {
		let mut stranger = UnixStream::connect(&agent.socket).await.expect("listens");
		stranger.write_all(b"\0\0\0\x02no").await.expect("written");
		let mut refused = Vec::new();
		let _ = timeout(STEP, stranger.read_to_end(&mut refused))
			.await
			.expect("in time");
	}
	let rpc = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&rpc).await;
	assert!(agent.agent.try_wait().expect("status").is_none());
}

#[tokio::test]
async fn under_listen_a_detached_child_survives_a_reconnect_and_is_found_again() {
	let dir = tempfile::tempdir().expect("tempdir");
	let agent = ListenAgent::start().await;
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
	let agent = ListenAgent::start().await;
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
	let agent = over_stdio().await;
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
	let agent = over_stdio().await;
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

async fn until(from: &mut (impl AsyncRead + Unpin), what: &str) -> String {
	let mut seen = String::new();
	let found = timeout(STEP, async {
		while !seen.contains(what) {
			let mut chunk = [0; 1024];
			let read = from.read(&mut chunk).await.expect("read");
			assert_ne!(read, 0, "ended after {seen:?}");
			seen.push_str(&String::from_utf8_lossy(&chunk[..read]));
		}
	});
	assert!(found.await.is_ok(), "no {what:?} in time");
	seen
}

#[tokio::test]
async fn under_listen_a_shell_goes_on_after_a_reconnect() {
	const SCRIPT: &str = "stty -echo; echo ready $$; \
		while read line; do echo \"$line $$ $(stty size)\"; done";
	let agent = ListenAgent::start().await;
	let rpc = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&rpc).await;
	let remote = rpc.remote(agent.address());
	let (tunnel, accept) = remote.pipe("shell").await.expect("offered");
	let spec = ShellSpec {
		program: Some("sh".to_owned()),
		args: vec!["-c".to_owned(), SCRIPT.to_owned()],
		env: vec![],
		env_clear: false,
		cwd: None,
		term: "xterm".to_owned(),
		cols: 80,
		rows: 24,
	};
	let shell = PtyClient::new(remote)
		.open_shell_with(tunnel, spec)
		.await
		.expect("opened");
	let stream = accept.accept().await.expect("accepted");
	let (mut output, mut input) = tokio::io::split(stream);
	let ready = until(&mut output, "\n").await;
	let pid = ready.trim().strip_prefix("ready ").expect("pid").to_owned();

	agent.detach(&rpc);
	sleep(Duration::from_millis(300)).await;
	let offline = shell.resize(1, 1).await;
	assert!(matches!(
		offline,
		Err(shell::Error::Rpc(RpcError::Disconnected))
	));
	input.write_all(b"offline\n").await.expect("buffered");
	agent.attach(&rpc).await;
	until(&mut output, &format!("offline {pid} 24 80")).await;

	timeout(STEP, shell.resize(132, 50))
		.await
		.expect("in time")
		.expect("resized");
	input.write_all(b"online\n").await.expect("written");
	until(&mut output, &format!("online {pid} 50 132")).await;
	drop(shell);
	assert!(gone(pid.parse().expect("pid")).await);
}

#[tokio::test]
async fn under_listen_a_socket_and_a_directory_are_kept_for_a_reconnect() {
	let agent = ListenAgent::start().await;
	let rpc = Rpc::<BifConfig>::new(Address::User);
	agent.attach(&rpc).await;
	let fs = FsClient::<BifConfig>::new(rpc.remote(agent.address()));
	let dir = fs.temp_dir().await.expect("created");
	let path = dir.path().await.expect("path");
	let socket = path.join("socket");
	let forward = ForwardClient::<BifConfig>::new(rpc.remote(agent.address()));
	let listener = forward
		.listen_unix(socket.to_string())
		.await
		.expect("listening");

	agent.detach(&rpc);
	sleep(Duration::from_millis(300)).await;
	let mut application = UnixStream::connect(&socket).await.expect("still there");
	application.write_all(b"hello").await.expect("written");
	agent.attach(&rpc).await;

	let accept = timeout(STEP, async {
		loop {
			let (tunnel, accept) = rpc
				.remote(agent.address())
				.pipe("socket")
				.await
				.expect("offered");
			match listener.accept(tunnel).await {
				Ok(()) => return accept,
				Err(unix_listener::Error::Rpc(RpcError::Disconnected)) => {
					sleep(Duration::from_millis(20)).await;
				}
				Err(e) => panic!("not accepted: {e}"),
			}
		}
	})
	.await
	.expect("in time");
	let mut stream = accept.accept().await.expect("stream");
	until(&mut stream, "hello").await;

	drop((listener, dir));
	timeout(STEP, async {
		while path.exists() {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("released");
}

#[tokio::test]
async fn sockets_are_private_and_short_whatever_the_length_of_tmpdir() {
	let tmp = DeepTmp::new();
	let runtime = socket::private_dir("remowt-test.").expect("created");
	sockets_work_outside(&tmp.path, Some(runtime.path())).await;
	sockets_work_outside(&tmp.path, None).await;
}

#[tokio::test]
async fn a_runtime_directory_too_long_for_sockets_is_named_at_once() {
	let runtime = DeepTmp::new();
	let agent = Command::new(agent_binary())
		.args(["real-agent", "--local", "--id"])
		.arg(ConnId::generate().to_string())
		.env("XDG_RUNTIME_DIR", &runtime.path)
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.expect("the agent starts");
	let ended = timeout(STEP, async {
		let mut agent = agent;
		let mut said = String::new();
		let stderr = agent.stderr.as_mut().expect("piped");
		stderr.read_to_string(&mut said).await.expect("read");
		(agent.wait().await.expect("waited"), said)
	})
	.await;
	let (status, said) = ended.expect("the agent ends without a client");
	assert!(!status.success());
	assert!(
		said.contains(runtime.path.to_str().expect("utf8")),
		"{said}"
	);
	assert!(said.contains("/agent.sock has 1"), "{said}");
	assert!(said.contains("bytes, more than the 107"), "{said}");
	let left = std::fs::read_dir(&runtime.path).expect("read").count();
	assert_eq!(left, 0);
}
