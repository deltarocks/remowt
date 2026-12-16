#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::Rpc;
use camino::Utf8PathBuf;
use remowt_endpoints::fs::FsClient;
use remowt_endpoints::subprocess::{
	DetachedClient, DetachedOutput, DetachedSpec, ExitStatus, LinkedClient, Process, SpawnSpec,
	StderrSpec, StdioSpec,
};
use remowt_link_shared::session::{AGENT_HELLO, HOST_SILENCE, HostLink, connect_host};
use remowt_link_shared::{Address, BifConfig};
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use tokio_vsock::{VsockAddr, VsockStream};

const BOOT: Duration = Duration::from_secs(60);
const STEP: Duration = Duration::from_secs(20);
const VSOCK_PORT: u32 = 5000;

fn cpio_entry(out: &mut Vec<u8>, ino: u32, name: &str, mode: u32, data: &[u8]) {
	let header = format!(
		"070701{ino:08x}{mode:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
		0,
		0,
		1,
		0,
		data.len(),
		0,
		0,
		0,
		0,
		name.len() + 1,
		0
	);
	out.extend_from_slice(header.as_bytes());
	out.extend_from_slice(name.as_bytes());
	out.push(0);
	while !out.len().is_multiple_of(4) {
		out.push(0);
	}
	out.extend_from_slice(data);
	while !out.len().is_multiple_of(4) {
		out.push(0);
	}
}

fn initrd(rig: &Path, agent: &Path, dir: &Path) -> PathBuf {
	let mut out = std::fs::read(rig.join("initrd")).expect("rig initrd");
	while !out.len().is_multiple_of(4) {
		out.push(0);
	}
	let binary = std::fs::read(agent).expect("agent binary");
	cpio_entry(&mut out, 1, "remowt-agent", 0o100755, &binary);
	cpio_entry(&mut out, 2, "TRAILER!!!", 0, &[]);
	let path = dir.join("initrd");
	std::fs::write(&path, out).expect("write initrd");
	path
}

struct Vm {
	_child: Child,
	serial: PathBuf,
	cid: u32,
	log: PathBuf,
}

fn boot(rig: &Path, agent: &Path, dir: &Path) -> Vm {
	let serial = dir.join("serial.sock");
	let log = dir.join("console.log");
	let cid = 3 + (std::process::id() % 60000);
	let child = Command::new("qemu-system-x86_64")
		.args(["-enable-kvm", "-m", "256", "-nographic", "-no-reboot"])
		.arg("-kernel")
		.arg(rig.join("bzImage"))
		.arg("-initrd")
		.arg(initrd(rig, agent, dir))
		.arg("-append")
		.arg(format!(
			"console=ttyS0 panic=-1 quiet remowt.serial=org.remowt.agent remowt.vsock={VSOCK_PORT}"
		))
		.args(["-device", "virtio-serial-pci", "-chardev"])
		.arg(format!(
			"socket,id=agent,path={},server=on,wait=off",
			serial.display()
		))
		.args([
			"-device",
			"virtserialport,chardev=agent,name=org.remowt.agent",
			"-device",
		])
		.arg(format!("vhost-vsock-pci,guest-cid={cid}"))
		.stdin(Stdio::null())
		.stdout(std::fs::File::create(&log).expect("console log"))
		.stderr(Stdio::inherit())
		.kill_on_drop(true)
		.spawn()
		.expect("qemu-system-x86_64 on PATH");
	Vm {
		_child: child,
		serial,
		cid,
		log,
	}
}

async fn serial_stream(vm: &Vm) -> UnixStream {
	timeout(BOOT, async {
		while !vm.serial.exists() {
			sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("qemu made the serial socket");
	UnixStream::connect(&vm.serial)
		.await
		.expect("connect serial")
}

async fn serial_link(rpc: &Rpc<BifConfig>, vm: &Vm) -> HostLink {
	let (r, w) = serial_stream(vm).await.into_split();
	connect_host(rpc.clone(), r, w)
}

async fn held_serial_link(rpc: &Rpc<BifConfig>, vm: &Vm) -> (HostLink, UnixStream) {
	let stream = serial_stream(vm).await.into_std().expect("std stream");
	let held = stream.try_clone().expect("clone the serial socket");
	let (r, w) = tokio::io::split(UnixStream::from_std(stream).expect("tokio stream"));
	(
		connect_host(rpc.clone(), r, w),
		UnixStream::from_std(held).expect("tokio stream"),
	)
}

async fn announced(stream: &mut UnixStream) -> bool {
	let mut wanted = AGENT_HELLO.to_vec();
	wanted.extend_from_slice(&0u64.to_be_bytes());
	let mut seen = Vec::new();
	let mut buf = [0u8; 4096];
	loop {
		match stream.read(&mut buf).await {
			Ok(0) | Err(_) => return false,
			Ok(n) => seen.extend_from_slice(&buf[..n]),
		}
		if seen.windows(wanted.len()).any(|w| w == wanted) {
			return true;
		}
	}
}

async fn vsock_link(rpc: &Rpc<BifConfig>, vm: &Vm) -> HostLink {
	let stream = timeout(BOOT, async {
		loop {
			match VsockStream::connect(VsockAddr::new(vm.cid, VSOCK_PORT)).await {
				Ok(stream) => return stream,
				Err(_) => sleep(Duration::from_millis(200)).await,
			}
		}
	})
	.await
	.expect("the vsock agent listens");
	let (r, w) = tokio::io::split(stream);
	connect_host(rpc.clone(), r, w)
}

async fn agent_of(link: &mut HostLink, vm: &Vm) -> Address {
	match timeout(BOOT, link.connected()).await {
		Ok(Some(agent)) => agent,
		_ => panic!(
			"no session; console:\n{}",
			std::fs::read_to_string(&vm.log).unwrap_or_default()
		),
	}
}

async fn read(rpc: &Rpc<BifConfig>, agent: &Address, path: &str) -> String {
	let fs: FsClient<BifConfig> = FsClient::new(rpc.remote(agent.clone()));
	let bytes = timeout(STEP, fs.read_file_tiny(Utf8PathBuf::from(path)))
		.await
		.expect("in time")
		.expect("read");
	String::from_utf8_lossy(&bytes).into_owned()
}

async fn cpu_ticks(rpc: &Rpc<BifConfig>, agent: &Address) -> u64 {
	let stat = read(rpc, agent, "/proc/self/stat").await;
	let fields: Vec<&str> = stat
		.rsplit_once(')')
		.expect("a stat line")
		.1
		.split_whitespace()
		.collect();
	fields[11].parse::<u64>().expect("utime") + fields[12].parse::<u64>().expect("stime")
}

async fn guest_ready(vm: &Vm) {
	timeout(BOOT, async {
		while !std::fs::read_to_string(&vm.log)
			.unwrap_or_default()
			.contains("remowt-guest-rig ready")
		{
			sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the guest boots");
}

fn sleeper(name: &str) -> (String, Vec<String>) {
	(
		"sh".to_owned(),
		vec![
			"-c".to_owned(),
			format!("echo $$ > /tmp/{name}; exec sleep 600"),
		],
	)
}

async fn pid_of(rpc: &Rpc<BifConfig>, agent: &Address, name: &str) -> u32 {
	timeout(STEP, async {
		loop {
			let fs: FsClient<BifConfig> = FsClient::new(rpc.remote(agent.clone()));
			if let Ok(pid) = fs
				.read_file_tiny(Utf8PathBuf::from(format!("/tmp/{name}")))
				.await && let Ok(pid) = String::from_utf8_lossy(&pid).trim().parse()
			{
				return pid;
			}
			sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the child wrote its pid")
}

async fn spawn_linked_sleeper(rpc: &Rpc<BifConfig>, agent: &Address, name: &str) -> (Process, u32) {
	let (program, args) = sleeper(name);
	let linked: LinkedClient<BifConfig> = LinkedClient::new(rpc.remote(agent.clone()));
	let process = timeout(
		STEP,
		linked.spawn(SpawnSpec {
			program,
			args,
			env: vec![],
			env_clear: false,
			cwd: None,
			stdin: StdioSpec::Null,
			stdout: StdioSpec::Null,
			stderr: StderrSpec::Null,
		}),
	)
	.await
	.expect("in time")
	.expect("spawned");
	(process, pid_of(rpc, agent, name).await)
}

async fn spawn_detached_sleeper(rpc: &Rpc<BifConfig>, agent: &Address, name: &str) -> u32 {
	let (program, args) = sleeper(name);
	let detached: DetachedClient<BifConfig> = DetachedClient::new(rpc.remote(agent.clone()));
	timeout(
		STEP,
		detached.spawn(DetachedSpec {
			program,
			args,
			env: vec![],
			env_clear: false,
			cwd: None,
			stdout: DetachedOutput::Null,
			stderr: DetachedOutput::Null,
		}),
	)
	.await
	.expect("in time")
	.expect("spawned");
	pid_of(rpc, agent, name).await
}

async fn process_alive(rpc: &Rpc<BifConfig>, agent: &Address, pid: u32) -> bool {
	let fs: FsClient<BifConfig> = FsClient::new(rpc.remote(agent.clone()));
	match timeout(
		STEP,
		fs.read_file_tiny(Utf8PathBuf::from(format!("/proc/{pid}/stat"))),
	)
	.await
	.expect("in time")
	{
		Ok(stat) => String::from_utf8_lossy(&stat)
			.rsplit_once(')')
			.is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z')),
		Err(_) => false,
	}
}

async fn exercise(rpc: &Rpc<BifConfig>, agent: &Address) {
	let cmdline = read(rpc, agent, "/proc/cmdline").await;
	assert!(
		cmdline.contains("remowt.serial=org.remowt.agent"),
		"{cmdline}"
	);

	let (pipe, accept) = timeout(STEP, rpc.remote(agent.clone()).pipe("stdout"))
		.await
		.expect("in time")
		.expect("pipe");
	let linked: LinkedClient<BifConfig> = LinkedClient::new(rpc.remote(agent.clone()));
	let process = timeout(
		STEP,
		linked.spawn(SpawnSpec {
			program: "sh".to_owned(),
			args: vec!["-c".to_owned(), "echo vm-$((40+2)); exit 7".to_owned()],
			env: vec![],
			env_clear: false,
			cwd: None,
			stdin: StdioSpec::Null,
			stdout: StdioSpec::Tunnel(pipe),
			stderr: StderrSpec::Null,
		}),
	)
	.await
	.expect("in time")
	.expect("spawned");
	let mut stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	let mut out = String::new();
	timeout(STEP, stream.read_to_string(&mut out))
		.await
		.expect("in time")
		.expect("read");
	assert_eq!(out, "vm-42\n");
	let status = timeout(STEP, process.wait())
		.await
		.expect("in time")
		.expect("waited");
	assert_eq!(status, ExitStatus::Code(7));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_serves_a_vm_host_over_virtio_serial_and_vsock() {
	let (Some(rig), Some(agent)) = (
		std::env::var_os("REMOWT_GUEST_RIG"),
		std::env::var_os("REMOWT_GUEST_AGENT"),
	) else {
		eprintln!("skipped: REMOWT_GUEST_RIG and REMOWT_GUEST_AGENT are not set");
		return;
	};
	let dir = tempfile::tempdir().expect("tempdir");
	let vm = boot(Path::new(&rig), Path::new(&agent), dir.path());
	let rpc = Rpc::<BifConfig>::new(Address::User);

	guest_ready(&vm).await;
	sleep(Duration::from_secs(2)).await;
	let (mut serial, mut held) = held_serial_link(&rpc, &vm).await;
	let first = agent_of(&mut serial, &vm).await;
	exercise(&rpc, &first).await;
	let (_linked_process, linked) = spawn_linked_sleeper(&rpc, &first, "linked").await;
	let detached = spawn_detached_sleeper(&rpc, &first, "detached").await;
	sleep(HOST_SILENCE + Duration::from_secs(5)).await;
	assert!(
		process_alive(&rpc, &first, linked).await,
		"an idle host without the ping handler lost its serial session"
	);

	drop(serial);
	let silent_since = tokio::time::Instant::now();
	assert!(
		timeout(HOST_SILENCE + Duration::from_secs(10), announced(&mut held))
			.await
			.unwrap_or(false),
		"the agent kept the session of a silent host"
	);
	eprintln!(
		"the agent ended the session {:?} after the host went silent",
		silent_since.elapsed()
	);
	let (r, w) = held.into_split();
	let mut serial = connect_host(rpc.clone(), r, w);
	assert_eq!(agent_of(&mut serial, &vm).await, first);
	assert!(
		!process_alive(&rpc, &first, linked).await,
		"a link child outlived the session of a silent host"
	);
	assert!(
		process_alive(&rpc, &first, detached).await,
		"a detached child died with the session"
	);
	let (_linked_process, linked) = spawn_linked_sleeper(&rpc, &first, "linked-again").await;

	drop(serial);
	sleep(Duration::from_secs(2)).await;
	let mut serial = serial_link(&rpc, &vm).await;
	assert_eq!(agent_of(&mut serial, &vm).await, first);
	exercise(&rpc, &first).await;
	assert!(
		!process_alive(&rpc, &first, linked).await,
		"a link child outlived its session"
	);
	assert!(
		process_alive(&rpc, &first, detached).await,
		"a detached child died with the session"
	);
	let ticks = cpu_ticks(&rpc, &first).await;
	eprintln!("the serial agent used {ticks} cpu ticks");
	assert!(
		ticks < 100,
		"the serial agent spins while no host is attached"
	);

	let detached: DetachedClient<BifConfig> = DetachedClient::new(rpc.remote(first.clone()));
	let _ = timeout(
		STEP,
		detached.spawn(DetachedSpec {
			program: "sh".to_owned(),
			args: vec!["-c".to_owned(), "kill -9 $PPID".to_owned()],
			env: vec![],
			env_clear: false,
			cwd: None,
			stdout: DetachedOutput::Null,
			stderr: DetachedOutput::Null,
		}),
	)
	.await;
	let restarted = timeout(
		BOOT,
		serial
			.agent
			.wait_for(|a| a.as_ref().is_some_and(|a| *a != first)),
	)
	.await
	.expect("the restarted agent is linked")
	.expect("open")
	.clone()
	.expect("an agent");
	exercise(&rpc, &restarted).await;

	let mut vsock = vsock_link(&rpc, &vm).await;
	let over_vsock = agent_of(&mut vsock, &vm).await;
	exercise(&rpc, &over_vsock).await;
	drop(vsock);
	let mut vsock = vsock_link(&rpc, &vm).await;
	assert_eq!(agent_of(&mut vsock, &vm).await, over_vsock);
	exercise(&rpc, &over_vsock).await;
}
