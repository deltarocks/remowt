use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use bifrostlink::{Rpc, Rtt};
use camino::Utf8PathBuf;
use remowt_endpoints::fs::FsClient;
use remowt_endpoints::subprocess::{
	ExitStatus, Lifetime, SpawnSpec, StderrSpec, StdioSpec, SubprocessClient,
};
use remowt_link_shared::port::child_port;
#[cfg(unix)]
use remowt_link_shared::session::{HOST_SILENCE, serve_keepalive};
use remowt_link_shared::session::{HostLink, connect_host};
use remowt_link_shared::{Address, BifConfig, ConnId};
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
#[cfg(unix)]
use tokio::time::Instant;
use tokio::time::{sleep, timeout};

const STEP: Duration = Duration::from_secs(60);
const AGENT: &str = r"C:\sbx\remowt-agent.exe";
const PIPE: &str = "remowt-test";

struct Vm {
	script: PathBuf,
	dir: PathBuf,
}

impl Vm {
	fn from_env() -> Option<Self> {
		Some(Self {
			script: std::env::var_os("SBX_WIN_VM")?.into(),
			dir: std::env::var_os("SBX_WIN_VM_DIR")?.into(),
		})
	}

	fn command(&self, args: &[&str]) -> Command {
		let mut cmd = Command::new(&self.script);
		cmd.arg(&self.dir).args(args);
		cmd
	}

	async fn run(&self, powershell: &str) -> String {
		let out = timeout(STEP, self.command(&["ssh", powershell]).output())
			.await
			.expect("in time")
			.expect("ssh runs");
		String::from_utf8_lossy(&out.stdout).into_owned()
	}

	fn piped(&self, args: &[&str]) -> Child {
		self.command(args)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit())
			.kill_on_drop(true)
			.spawn()
			.expect("ssh starts")
	}
}

fn encoded(script: &str) -> String {
	let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
	format!(
		"powershell -NoProfile -EncodedCommand {}",
		base64::engine::general_purpose::STANDARD.encode(utf16)
	)
}

fn cmd(line: &str) -> SpawnSpec {
	SpawnSpec {
		program: "cmd".to_owned(),
		args: vec!["/c".to_owned(), line.to_owned()],
		env: vec![],
		env_clear: false,
		cwd: None,
		stdin: StdioSpec::Null,
		stdout: StdioSpec::Null,
		stderr: StderrSpec::Null,
	}
}

async fn pings(vm: &Vm, count: u32) -> usize {
	vm.run(&encoded(&format!(
		"@(Get-CimInstance Win32_Process -Filter \"Name='PING.EXE'\" | Where-Object {{ $_.CommandLine -like '*-n {count} *' }}).Count"
	)))
	.await
	.trim()
	.parse()
	.unwrap_or(usize::MAX)
}

async fn spawned(client: &SubprocessClient<BifConfig>, spec: SpawnSpec, lifetime: Lifetime) -> u64 {
	timeout(STEP, client.spawn_with(spec, lifetime))
		.await
		.expect("in time")
		.expect("linked")
		.expect("spawned")
}

async fn status(client: &SubprocessClient<BifConfig>, id: u64) -> ExitStatus {
	timeout(STEP, client.wait_status(id))
		.await
		.expect("in time")
		.expect("linked")
		.expect("waited")
}

async fn exercise(rpc: &Rpc<BifConfig>, agent: &Address) {
	let fs: FsClient<BifConfig> = FsClient::new(rpc.remote(agent.clone()));
	let hosts = timeout(
		STEP,
		fs.read_file_tiny(Utf8PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts")),
	)
	.await
	.expect("in time")
	.expect("linked")
	.expect("read");
	assert!(!hosts.is_empty());

	let sub: SubprocessClient<BifConfig> = SubprocessClient::new(rpc.remote(agent.clone()));
	let (pipe, accept) = timeout(STEP, rpc.remote(agent.clone()).pipe("stdout"))
		.await
		.expect("in time")
		.expect("pipe");
	let mut echo = cmd("echo win-42");
	echo.stdout = StdioSpec::Tunnel(pipe);
	let id = spawned(&sub, echo, Lifetime::Detached).await;
	let mut stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	let mut out = String::new();
	timeout(STEP, stream.read_to_string(&mut out))
		.await
		.expect("in time")
		.expect("read");
	assert_eq!(out.trim_end(), "win-42");
	assert_eq!(status(&sub, id).await, ExitStatus::Code(0));

	let id = spawned(&sub, cmd("exit 7"), Lifetime::Detached).await;
	assert_eq!(status(&sub, id).await, ExitStatus::Code(7));

	let id = spawned(&sub, cmd("ping -n 600 127.0.0.1 >nul"), Lifetime::Detached).await;
	timeout(STEP, sub.kill(id, 15))
		.await
		.expect("in time")
		.expect("linked")
		.expect("killed");
	assert_eq!(status(&sub, id).await, ExitStatus::Code(1));
}

async fn copy_relay(vm: &Vm) -> String {
	let relay = std::env::var_os("REMOWT_WINDOWS_RELAY")
		.expect("REMOWT_WINDOWS_RELAY names the pipe_relay example built for Windows");
	let copied = vm
		.command(&["scp-to", "C:/Windows/Temp/"])
		.arg(relay)
		.status()
		.await
		.expect("scp runs");
	assert!(copied.success());
	format!(r"C:\Windows\Temp\pipe_relay.exe {PIPE}")
}

static VM_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CLEAN_UP: &str = "Get-CimInstance Win32_Process | Where-Object { ($_.ExecutablePath -eq 'C:\\sbx\\remowt-agent.exe') -or ($_.Name -eq 'PING.EXE' -and $_.CommandLine -match '-n 60[0-4] ') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }";

async fn prepare(vm: &Vm) {
	vm.run(&encoded(CLEAN_UP)).await;
	if let Some(exe) = std::env::var_os("REMOWT_WINDOWS_AGENT") {
		let copied = vm
			.command(&["scp-to", "C:/sbx/"])
			.arg(exe)
			.status()
			.await
			.expect("scp runs");
		assert!(copied.success());
	}
}

async fn start_in_background(vm: &Vm, args: &str, log: &str) {
	let started = vm
		.run(&encoded(&format!(
			"(Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = 'cmd /c {AGENT} real-agent --local {args} 2> C:\\Windows\\Temp\\remowt-{log}.log' }}).ReturnValue"
		)))
		.await;
	assert_eq!(started.trim(), "0", "starting the agent with {args}");
}

async fn guest_log(vm: &Vm, log: &str) -> String {
	vm.run(&encoded(&format!(
		"Get-Content C:\\Windows\\Temp\\remowt-{log}.log -ErrorAction SilentlyContinue"
	)))
	.await
}

async fn session(vm: &Vm, link: &mut HostLink, log: &str) -> Address {
	match timeout(STEP, link.connected()).await {
		Ok(Some(agent)) => agent,
		_ => panic!(
			"no session; the agent logged:\n{}",
			guest_log(vm, log).await
		),
	}
}

async fn families(vm: &Vm, sub: &SubprocessClient<BifConfig>, linked: u32, detached: u32) {
	spawned(
		sub,
		cmd(&format!(
			"start /b ping -n {linked} 127.0.0.1 >nul & ping -n {linked} 127.0.0.1 >nul"
		)),
		Lifetime::Link,
	)
	.await;
	spawned(
		sub,
		cmd(&format!(
			"start /b ping -n {detached} 127.0.0.1 >nul & ping -n {detached} 127.0.0.1 >nul"
		)),
		Lifetime::Detached,
	)
	.await;
	sleep(Duration::from_secs(2)).await;
	assert_eq!(pings(vm, linked).await, 2);
	assert_eq!(pings(vm, detached).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_windows_agent_serves_stdio_and_a_named_pipe() {
	let Some(vm) = Vm::from_env() else {
		eprintln!("skipped: SBX_WIN_VM and SBX_WIN_VM_DIR are not set");
		return;
	};
	let _vm = VM_LOCK.lock().await;
	prepare(&vm).await;

	let id = ConnId::generate();
	let mut ssh = vm.piped(&[
		"ssh",
		AGENT,
		"real-agent",
		"--local",
		"--id",
		&id.to_string(),
	]);
	let rpc = Rpc::<BifConfig>::new(Address::User);
	let agent = Address::Agent(id);
	rpc.add_direct(
		agent.clone(),
		child_port(
			ssh.stdout.take().expect("piped"),
			ssh.stdin.take().expect("piped"),
		),
		Rtt(0),
	)
	.expect("fresh link");
	exercise(&rpc, &agent).await;

	let sub: SubprocessClient<BifConfig> = SubprocessClient::new(rpc.remote(agent.clone()));
	families(&vm, &sub, 601, 602).await;
	rpc.remove_direct(agent.clone());
	let _ = timeout(STEP, ssh.wait()).await;
	sleep(Duration::from_secs(2)).await;
	let linked = pings(&vm, 601).await;
	let detached = pings(&vm, 602).await;
	eprintln!(
		"after the stdio link and its ssh session closed: {linked} linked and {detached} detached pings are left"
	);
	assert_eq!(linked, 0, "link children outlived the link");

	start_in_background(&vm, &format!("--pipe {PIPE}"), "pipe").await;
	let relay = copy_relay(&vm).await;
	let mut first_agent = None;
	for round in 0..2 {
		let mut relayed = vm.piped(&["ssh", &relay]);
		let mut link = connect_host(
			rpc.clone(),
			relayed.stdout.take().expect("piped"),
			relayed.stdin.take().expect("piped"),
		);
		let over_pipe = session(&vm, &mut link, "pipe").await;
		if let Some(first) = &first_agent {
			assert_eq!(&over_pipe, first, "round {round} reached another agent");
		}
		first_agent = Some(over_pipe.clone());
		exercise(&rpc, &over_pipe).await;
		drop(link);
		let _ = relayed.start_kill();
		let _ = relayed.wait().await;
	}

	vm.run(&encoded(CLEAN_UP)).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_windows_agent_serves_a_virtio_serial_port() {
	let (Some(vm), Some(socket)) = (Vm::from_env(), std::env::var_os("SBX_WIN_VM_SERIAL")) else {
		eprintln!("skipped: SBX_WIN_VM, SBX_WIN_VM_DIR and SBX_WIN_VM_SERIAL are not set");
		return;
	};
	let _vm = VM_LOCK.lock().await;
	prepare(&vm).await;
	start_in_background(&vm, "--serial org.remowt.agent", "serial").await;
	let rpc = Rpc::<BifConfig>::new(Address::User);
	serve_keepalive(&rpc);
	let serial_link = || async {
		let stream = tokio::net::UnixStream::connect(&socket)
			.await
			.expect("the serial socket of the run");
		let (reader, writer) = stream.into_split();
		connect_host(rpc.clone(), reader, writer)
	};

	let mut link = serial_link().await;
	let agent = session(&vm, &mut link, "serial").await;
	exercise(&rpc, &agent).await;
	let sub: SubprocessClient<BifConfig> = SubprocessClient::new(rpc.remote(agent.clone()));
	families(&vm, &sub, 603, 604).await;
	sleep(HOST_SILENCE + Duration::from_secs(5)).await;
	assert_eq!(
		pings(&vm, 603).await,
		2,
		"an idle host lost its serial session"
	);

	drop(link);
	let detached_at = Instant::now();
	let deadline = detached_at + HOST_SILENCE + Duration::from_secs(15);
	while pings(&vm, 603).await != 0 {
		assert!(
			Instant::now() < deadline,
			"link children outlived a detached host; the agent logged:\n{}",
			guest_log(&vm, "serial").await
		);
		sleep(Duration::from_secs(1)).await;
	}
	eprintln!(
		"link children were gone {:?} after the host detached",
		detached_at.elapsed()
	);
	assert_eq!(
		pings(&vm, 604).await,
		2,
		"detached children died with the serial session"
	);

	let mut link = serial_link().await;
	assert_eq!(
		session(&vm, &mut link, "serial").await,
		agent,
		"the reconnect reached another agent"
	);
	sleep(Duration::from_secs(2)).await;
	assert_eq!(
		pings(&vm, 603).await,
		0,
		"link children outlived their serial session"
	);
	assert_eq!(
		pings(&vm, 604).await,
		2,
		"detached children died with the serial session"
	);
	exercise(&rpc, &agent).await;

	drop(link);
	vm.run(&encoded(CLEAN_UP)).await;
}
