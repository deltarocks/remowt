#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::hello::Methods;
use bifrostlink::{Rpc, Rtt};
use camino::Utf8PathBuf;
use remowt_endpoints::fs::{FileWrite, FsClient, WriteSpec};
use remowt_link_shared::generated::remowt::fs::file_write;
use remowt_link_shared::link::{self, Initiator, KeyPair, PublicKey};
use remowt_link_shared::pipe::PipeWriteStream;
use remowt_link_shared::port::child_port;
use remowt_link_shared::{Address, BifConfig, ConnId};
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const STEP: Duration = Duration::from_secs(20);

fn agent_binary() -> PathBuf {
	std::env::var_os("REMOWT_TEST_AGENT")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_remowt-agent")))
}

async fn over_stdio() -> (Child, Rpc<BifConfig>, Address) {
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
	let address = Address::Agent(id);
	link::reach(&rpc, child_port(stdout, stdin), &address)
		.await
		.expect("linked");
	(agent, rpc, address)
}

struct Listening {
	agent: Child,
	socket: PathBuf,
	key: KeyPair,
	agent_key: PublicKey,
	address: Address,
}

async fn listening(dir: &Path) -> Listening {
	let socket = dir.join("agent.sock");
	let key = KeyPair::generate();
	let id = ConnId::generate();
	let mut agent = Command::new(agent_binary())
		.args(["real-agent", "--local", "--id", &id.to_string(), "--listen"])
		.arg(&socket)
		.args(["--client-key", &link::key_to_hex(&key.public())])
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit())
		.kill_on_drop(true)
		.spawn()
		.expect("the agent starts");
	let said = agent.stdout.as_mut().expect("piped");
	let agent_key = timeout(STEP, link::read_key(said))
		.await
		.expect("in time")
		.expect("a key");
	Listening {
		agent,
		socket,
		key,
		agent_key,
		address: Address::Agent(id),
	}
}

async fn attach(rpc: &Rpc<BifConfig>, to: &Listening) {
	let stream = UnixStream::connect(&to.socket)
		.await
		.expect("the agent listens");
	let (reader, writer) = stream.into_split();
	let methods = Methods::new().method(Initiator::new(to.key.clone(), to.agent_key));
	let port = child_port(reader, writer);
	let link = link::connect(port, &methods, &Address::User, &to.address).await;
	rpc.add_link(link.expect("linked"), Rtt(0))
		.expect("fresh link");
}

fn spec(path: &Path, mode: u32, parents: Option<u32>) -> WriteSpec {
	WriteSpec {
		path: Utf8PathBuf::try_from(path.to_owned()).expect("utf8"),
		mode: Some(mode),
		parents,
	}
}

async fn open(
	rpc: &Rpc<BifConfig>,
	agent: &Address,
	spec: WriteSpec,
) -> (FileWrite, PipeWriteStream) {
	let remote = rpc.remote(agent.clone());
	let (pipe, accept) = timeout(STEP, remote.read_pipe("write"))
		.await
		.expect("in time")
		.expect("offered");
	let write = timeout(
		STEP,
		FsClient::<BifConfig>::new(remote).write_file(spec, pipe),
	)
	.await
	.expect("in time")
	.expect("opened");
	let stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	(write, stream)
}

async fn finish(write: &FileWrite, len: u64) -> Result<(), file_write::Error> {
	timeout(STEP, write.finish(len)).await.expect("in time")
}

fn temps(dir: &Path) -> Vec<String> {
	std::fs::read_dir(dir)
		.map(|entries| {
			entries
				.filter_map(Result::ok)
				.map(|e| e.file_name().to_string_lossy().into_owned())
				.filter(|name| name.starts_with('.') && name.ends_with(".tmp"))
				.collect()
		})
		.unwrap_or_default()
}

async fn no_temps(dir: &Path) {
	timeout(STEP, async {
		while !temps(dir).is_empty() {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("temporary files are left: {:?}", temps(dir)));
}

async fn until_temp(dir: &Path) {
	timeout(STEP, async {
		while temps(dir).is_empty() {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the write made its temporary file");
}

fn mode(path: &Path) -> u32 {
	std::fs::metadata(path).expect("stat").permissions().mode() & 0o777
}

#[tokio::test]
async fn a_complete_write_commits_with_its_mode_and_parents() {
	let (_agent, rpc, agent) = over_stdio().await;
	let dir = tempfile::tempdir().expect("tempdir");
	let parent = dir.path().join("secrets/deep");
	let target = parent.join("one.json");
	let (write, mut stream) = open(&rpc, &agent, spec(&target, 0o600, Some(0o700))).await;
	stream.write_all(b"{\"a\":1}").await.expect("write");
	stream.shutdown().await.expect("shutdown");
	finish(&write, 7).await.expect("committed");
	assert_eq!(std::fs::read(&target).expect("read"), b"{\"a\":1}");
	assert_eq!(mode(&target), 0o600);
	assert_eq!(mode(&parent), 0o700);
	assert_eq!(mode(&dir.path().join("secrets")), 0o700);
	assert!(temps(&parent).is_empty());

	let (write, mut stream) = open(&rpc, &agent, spec(&target, 0o640, None)).await;
	stream.write_all(b"two").await.expect("write");
	stream.shutdown().await.expect("shutdown");
	finish(&write, 3).await.expect("committed");
	assert_eq!(std::fs::read(&target).expect("read"), b"two");
	assert_eq!(mode(&target), 0o640);
	let again = finish(&write, 3).await;
	assert!(
		matches!(again, Err(file_write::Error::WriteFailed(_))),
		"{again:?}"
	);
}

#[tokio::test]
async fn a_dropped_link_mid_stream_leaves_the_target_under_listen() {
	let dir = remowt_link_shared::socket::private_dir("remowt-test.").expect("tempdir");
	let mut listening = listening(dir.path()).await;
	let agent = listening.address.clone();
	let target = dir.path().join("secret");
	std::fs::write(&target, "old").expect("old");
	let rpc = Rpc::<BifConfig>::new(Address::User);
	attach(&rpc, &listening).await;
	let (_write, mut stream) = open(&rpc, &agent, spec(&target, 0o600, None)).await;
	stream.write_all(b"half of the new").await.expect("write");
	stream.flush().await.expect("flush");
	until_temp(dir.path()).await;
	rpc.remove_direct(agent.clone());
	no_temps(dir.path()).await;
	assert_eq!(std::fs::read(&target).expect("read"), b"old");
	assert!(listening.agent.try_wait().expect("status").is_none());
}

#[tokio::test]
async fn a_dropped_link_mid_stream_leaves_the_target_when_the_agent_exits() {
	let (mut agent_process, rpc, agent) = over_stdio().await;
	let dir = tempfile::tempdir().expect("tempdir");
	let target = dir.path().join("secret");
	std::fs::write(&target, "old").expect("old");
	let (_write, mut stream) = open(&rpc, &agent, spec(&target, 0o600, None)).await;
	stream.write_all(b"half of the new").await.expect("write");
	stream.flush().await.expect("flush");
	until_temp(dir.path()).await;
	rpc.remove_direct(agent.clone());
	timeout(STEP, agent_process.wait())
		.await
		.expect("the agent exits")
		.expect("status");
	no_temps(dir.path()).await;
	assert_eq!(std::fs::read(&target).expect("read"), b"old");
}

#[tokio::test]
async fn a_released_write_aborts_even_with_all_its_data() {
	let (_agent, rpc, agent) = over_stdio().await;
	let dir = tempfile::tempdir().expect("tempdir");
	let target = dir.path().join("secret");
	std::fs::write(&target, "old").expect("old");
	let (write, mut stream) = open(&rpc, &agent, spec(&target, 0o600, None)).await;
	stream.write_all(b"new").await.expect("write");
	stream.shutdown().await.expect("shutdown");
	until_temp(dir.path()).await;
	drop(write);
	no_temps(dir.path()).await;
	assert_eq!(std::fs::read(&target).expect("read"), b"old");
}

#[tokio::test]
async fn a_short_stream_is_not_committed() {
	let (_agent, rpc, agent) = over_stdio().await;
	let dir = tempfile::tempdir().expect("tempdir");
	let target = dir.path().join("secret");
	std::fs::write(&target, "old").expect("old");
	let (write, mut stream) = open(&rpc, &agent, spec(&target, 0o600, None)).await;
	stream.write_all(b"ne").await.expect("write");
	stream.shutdown().await.expect("shutdown");
	let short = finish(&write, 3).await;
	assert!(
		matches!(short, Err(file_write::Error::WriteFailed(_))),
		"{short:?}"
	);
	no_temps(dir.path()).await;
	assert_eq!(std::fs::read(&target).expect("read"), b"old");
}

#[tokio::test]
async fn a_large_stream_is_written() {
	let (_agent, rpc, agent) = over_stdio().await;
	let dir = tempfile::tempdir().expect("tempdir");
	let target = dir.path().join("large");
	let data: Vec<u8> = (0..32u32 << 20)
		.map(|i| (i * 31 + i / 4099) as u8)
		.collect();
	let (write, mut stream) = open(&rpc, &agent, spec(&target, 0o644, None)).await;
	timeout(Duration::from_secs(120), stream.write_all(&data))
		.await
		.expect("in time")
		.expect("write");
	stream.shutdown().await.expect("shutdown");
	timeout(Duration::from_secs(120), write.finish(data.len() as u64))
		.await
		.expect("in time")
		.expect("committed");
	assert!(std::fs::read(&target).expect("read") == data);
}

#[tokio::test]
async fn a_relative_path_is_refused() {
	let (_agent, rpc, agent) = over_stdio().await;
	let remote = rpc.remote(agent);
	let (pipe, _accept) = remote.read_pipe("write").await.expect("offered");
	let refused = timeout(
		STEP,
		FsClient::<BifConfig>::new(remote).write_file(
			WriteSpec {
				path: "relative/secret".into(),
				mode: None,
				parents: None,
			},
			pipe,
		),
	)
	.await
	.expect("in time");
	assert!(
		matches!(refused, Err(remowt_endpoints::fs::Error::WriteFailed(_))),
		"{refused:?}"
	);
}
