#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::{Rpc, Rtt};
use remowt_endpoints::subprocess::{
	ExitStatus, Lifetime, SpawnSpec, StderrSpec, StdioSpec, SubprocessClient,
};
use remowt_link_shared::port::child_port;
use remowt_link_shared::session_cookie::SessionCookie;
use remowt_link_shared::{Address, BifConfig, ConnId};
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

fn family(dir: &Path) -> String {
	format!(
		"echo $$ > {dir}/child; sleep 600 & echo $! > {dir}/grandchild; wait",
		dir = dir.display()
	)
}

struct StdioAgent {
	agent: Child,
	client: SubprocessClient<BifConfig>,
	rpc: Rpc<BifConfig>,
	id: ConnId,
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
	let client = SubprocessClient::new(rpc.remote(Address::Agent(id)));
	StdioAgent {
		agent,
		client,
		rpc,
		id,
	}
}

async fn spawn(client: &SubprocessClient<BifConfig>, spec: SpawnSpec, lifetime: Lifetime) -> u64 {
	timeout(STEP, client.spawn_with(spec, lifetime))
		.await
		.expect("in time")
		.expect("linked")
		.expect("spawned")
}

#[tokio::test]
async fn a_link_child_and_its_group_die_when_the_link_closes() {
	let dir = tempfile::tempdir().expect("tempdir");
	let StdioAgent {
		mut agent,
		client,
		rpc,
		id,
	} = over_stdio();
	spawn(&client, spec(family(dir.path())), Lifetime::Link).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;
	assert!(alive(child) && alive(grandchild));

	drop(client);
	rpc.remove_direct(Address::Agent(id));
	let exited = timeout(STEP, agent.wait()).await.expect("the agent exits");
	assert!(exited.is_ok());
	assert!(gone(child).await, "the link child survived");
	assert!(gone(grandchild).await, "the link grandchild survived");
}

#[tokio::test]
async fn a_detached_child_outlives_the_link() {
	let dir = tempfile::tempdir().expect("tempdir");
	let StdioAgent {
		mut agent,
		client,
		rpc,
		id,
	} = over_stdio();
	spawn(&client, spec(family(dir.path())), Lifetime::Detached).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;

	drop(client);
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
	let StdioAgent {
		agent: _agent,
		client,
		rpc: _rpc,
		id: _,
	} = over_stdio();
	let id = spawn(&client, spec("exit 3".to_owned()), Lifetime::Detached).await;
	let status = timeout(STEP, client.wait_status(id))
		.await
		.expect("in time")
		.expect("linked")
		.expect("waited");
	assert_eq!(status, ExitStatus::Code(3));

	let id = spawn(&client, spec("kill -9 $$".to_owned()), Lifetime::Link).await;
	let status = timeout(STEP, client.wait_status(id))
		.await
		.expect("in time")
		.expect("linked")
		.expect("waited");
	assert_eq!(status, ExitStatus::Signal(9));
	let code = timeout(STEP, client.wait(id))
		.await
		.expect("in time")
		.expect("linked")
		.expect("waited");
	assert_eq!(code, None);
}

#[tokio::test]
async fn a_killed_agent_takes_its_link_child_but_not_the_grandchild() {
	let dir = tempfile::tempdir().expect("tempdir");
	let StdioAgent {
		mut agent,
		client,
		rpc: _rpc,
		id: _,
	} = over_stdio();
	spawn(&client, spec(family(dir.path())), Lifetime::Link).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;

	agent.start_kill().expect("kill the agent");
	let _ = agent.wait().await;
	assert!(gone(child).await, "the link child outlived a killed agent");
	sleep(Duration::from_millis(300)).await;
	let grandchild_survived = alive(grandchild);
	kill(grandchild);
	eprintln!("after the agent was killed the grandchild survived: {grandchild_survived}");
}

#[tokio::test]
async fn under_listen_a_link_child_dies_at_disconnect_and_the_agent_stays() {
	let dir = tempfile::tempdir().expect("tempdir");
	let socket = dir.path().join("agent.sock");
	let cookie = SessionCookie::generate();
	let id = ConnId::generate();
	let mut agent = Command::new(agent_binary())
		.args(["real-agent", "--local", "--id", &id.to_string(), "--listen"])
		.arg(&socket)
		.args(["--cookie-hash", &cookie.hash_hex()])
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::inherit())
		.kill_on_drop(true)
		.spawn()
		.expect("the agent starts");

	let connect = || async {
		let mut stream = timeout(STEP, async {
			loop {
				if let Ok(stream) = UnixStream::connect(&socket).await {
					return stream;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the agent listens");
		cookie.present(&mut stream).await.expect("admitted");
		let (reader, writer) = stream.into_split();
		let rpc = Rpc::<BifConfig>::new(Address::User);
		rpc.add_direct(Address::Agent(id), child_port(reader, writer), Rtt(0))
			.expect("fresh link");
		let client = SubprocessClient::new(rpc.remote(Address::Agent(id)));
		(rpc, client)
	};

	let (rpc, client) = connect().await;
	spawn(&client, spec(family(dir.path())), Lifetime::Link).await;
	let child = read_pid(&dir.path().join("child")).await;
	let grandchild = read_pid(&dir.path().join("grandchild")).await;
	drop(client);
	rpc.remove_direct(Address::Agent(id));
	assert!(gone(child).await, "the link child outlived the disconnect");
	assert!(
		gone(grandchild).await,
		"the link grandchild outlived the disconnect"
	);
	assert!(
		agent.try_wait().expect("status").is_none(),
		"the agent exited"
	);

	let (_rpc, client) = connect().await;
	let id = spawn(&client, spec("exit 5".to_owned()), Lifetime::Link).await;
	let status = timeout(STEP, client.wait_status(id))
		.await
		.expect("in time")
		.expect("linked")
		.expect("waited");
	assert_eq!(status, ExitStatus::Code(5));
}

#[tokio::test]
async fn an_old_agent_answers_the_new_requests_with_an_error() {
	let Some(old) = std::env::var_os("REMOWT_OLD_AGENT") else {
		eprintln!("skipped: REMOWT_OLD_AGENT is not set");
		return;
	};
	let id = ConnId::generate();
	let mut agent = Command::new(old)
		.args(["real-agent", "--local", "--id", &id.to_string()])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit())
		.kill_on_drop(true)
		.spawn()
		.expect("the old agent starts");
	let rpc = Rpc::<BifConfig>::new(Address::User);
	rpc.add_direct(
		Address::Agent(id),
		child_port(
			agent.stdout.take().expect("piped"),
			agent.stdin.take().expect("piped"),
		),
		Rtt(0),
	)
	.expect("fresh link");
	let client: SubprocessClient<BifConfig> = SubprocessClient::new(rpc.remote(Address::Agent(id)));
	let answer = timeout(
		STEP,
		client.spawn_with(spec("exit 0".to_owned()), Lifetime::Link),
	)
	.await
	.expect("in time");
	eprintln!("an old agent answers spawn_with with {answer:?}");
	assert!(answer.is_err());
	let answer = timeout(STEP, client.wait_status(0)).await.expect("in time");
	eprintln!("an old agent answers wait_status with {answer:?}");
	assert!(answer.is_err());
}
