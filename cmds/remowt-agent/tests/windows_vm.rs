use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use bifrostlink::Rpc;
use camino::Utf8PathBuf;
use remowt_endpoints::fs::FsClient;
use remowt_endpoints::subprocess::{
	DetachedClient, DetachedOutput, DetachedSpec, ExitStatus, LinkedClient, ProcId, Process,
	SpawnSpec, StderrSpec, StdioSpec,
};
use remowt_link_shared::link;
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

fn detached_cmd(line: &str) -> DetachedSpec {
	DetachedSpec {
		program: "cmd".to_owned(),
		args: vec!["/c".to_owned(), line.to_owned()],
		env: vec![],
		env_clear: false,
		cwd: None,
		stdout: DetachedOutput::Null,
		stderr: DetachedOutput::Null,
	}
}

async fn linked(rpc: &Rpc<BifConfig>, agent: &Address, spec: SpawnSpec) -> Process {
	let client: LinkedClient<BifConfig> = LinkedClient::new(rpc.remote(agent.clone()));
	timeout(STEP, client.spawn(spec))
		.await
		.expect("in time")
		.expect("spawned")
}

async fn detached(rpc: &Rpc<BifConfig>, agent: &Address, spec: DetachedSpec) -> ProcId {
	let client: DetachedClient<BifConfig> = DetachedClient::new(rpc.remote(agent.clone()));
	timeout(STEP, client.spawn(spec))
		.await
		.expect("in time")
		.expect("spawned")
}

async fn status(process: &Process) -> ExitStatus {
	timeout(STEP, process.wait())
		.await
		.expect("in time")
		.expect("waited")
}

async fn output_of(rpc: &Rpc<BifConfig>, agent: &Address, line: &str) -> String {
	let (pipe, accept) = timeout(STEP, rpc.remote(agent.clone()).pipe("stdout"))
		.await
		.expect("in time")
		.expect("pipe");
	let mut spec = cmd(line);
	spec.stdout = StdioSpec::Tunnel(pipe);
	let process = linked(rpc, agent, spec).await;
	let mut stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	let mut out = String::new();
	timeout(STEP, stream.read_to_string(&mut out))
		.await
		.expect("in time")
		.expect("read");
	assert_eq!(status(&process).await, ExitStatus::Code(0));
	out.trim_end().to_owned()
}

async fn exercise(rpc: &Rpc<BifConfig>, agent: &Address) {
	let fs: FsClient<BifConfig> = FsClient::new(rpc.remote(agent.clone()));
	let hosts = timeout(
		STEP,
		fs.read_file_tiny(Utf8PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts")),
	)
	.await
	.expect("in time")
	.expect("read");
	assert!(!hosts.is_empty());

	assert_eq!(output_of(rpc, agent, "echo win-42").await, "win-42");

	let seven = linked(rpc, agent, cmd("exit 7")).await;
	assert_eq!(status(&seven).await, ExitStatus::Code(7));

	let ping = linked(rpc, agent, cmd("ping -n 600 127.0.0.1 >nul")).await;
	timeout(STEP, ping.kill(15))
		.await
		.expect("in time")
		.expect("killed");
	assert_eq!(status(&ping).await, ExitStatus::Code(1));

	let client: DetachedClient<BifConfig> = DetachedClient::new(rpc.remote(agent.clone()));
	let eight = detached(rpc, agent, detached_cmd("exit 8")).await;
	let waited = timeout(STEP, client.wait(eight))
		.await
		.expect("in time")
		.expect("waited");
	assert_eq!(waited, ExitStatus::Code(8));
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

const CLEAN_UP: &str = "if (Get-Service remowt-agent -ErrorAction SilentlyContinue) { sc.exe delete remowt-agent | Out-Null; Stop-Service remowt-agent -Force -ErrorAction SilentlyContinue }; Get-CimInstance Win32_Process | Where-Object { ($_.ExecutablePath -eq 'C:\\sbx\\remowt-agent.exe') -or ($_.Name -eq 'PING.EXE' -and $_.CommandLine -match '-n 60[0-9] ') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }";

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

async fn families(
	vm: &Vm,
	rpc: &Rpc<BifConfig>,
	agent: &Address,
	link_pings: u32,
	detached_pings: u32,
) -> Process {
	let process = linked(
		rpc,
		agent,
		cmd(&format!(
			"start /b ping -n {link_pings} 127.0.0.1 >nul & ping -n {link_pings} 127.0.0.1 >nul"
		)),
	)
	.await;
	detached(
		rpc,
		agent,
		detached_cmd(&format!(
			"start /b ping -n {detached_pings} 127.0.0.1 >nul & ping -n {detached_pings} 127.0.0.1 >nul"
		)),
	)
	.await;
	sleep(Duration::from_secs(2)).await;
	assert_eq!(pings(vm, link_pings).await, 2);
	assert_eq!(pings(vm, detached_pings).await, 2);
	process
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
	link::reach(
		&rpc,
		child_port(
			ssh.stdout.take().expect("piped"),
			ssh.stdin.take().expect("piped"),
		),
		&agent,
	)
	.await
	.expect("linked");
	exercise(&rpc, &agent).await;

	let _held = families(&vm, &rpc, &agent, 601, 602).await;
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
	let mut answer = String::new();
	let acl = timeout(STEP, async {
		loop {
			answer = vm
				.run(&encoded(&format!(
					"try {{ (Get-Acl -Path '\\\\.\\pipe\\{PIPE}').Sddl }} catch {{ $_.Exception.Message }}"
				)))
				.await;
			if answer.contains("D:") {
				return answer.trim().to_owned();
			}
			sleep(Duration::from_millis(500)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("no ACL of the pipe; Get-Acl answered: {answer}"));
	eprintln!("the pipe's security descriptor: {acl}");
	assert!(
		acl.contains("D:P") && acl.contains(";;;SY)") && acl.contains(";;;BA)"),
		"{acl}"
	);
	assert!(
		!acl.contains(";;;WD)") && !acl.contains(";;;AN)") && !acl.contains(";;;BU)"),
		"{acl}"
	);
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
	let _held = families(&vm, &rpc, &agent, 603, 604).await;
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

#[cfg(unix)]
async fn agent_exe(vm: &Vm, args: &str) -> String {
	vm.run(&encoded(&format!(
		"& '{AGENT}' {args} 2>&1 | Out-String; \"exit $LASTEXITCODE\""
	)))
	.await
}

#[cfg(unix)]
fn powershell(script: &str) -> SpawnSpec {
	let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
	let mut spec = cmd("");
	spec.program = "powershell".to_owned();
	spec.args = vec![
		"-NoProfile".to_owned(),
		"-EncodedCommand".to_owned(),
		base64::engine::general_purpose::STANDARD.encode(utf16),
	];
	spec
}

#[cfg(unix)]
async fn service_processes(vm: &Vm) -> Vec<u32> {
	vm.run(&encoded(
		"Get-Process remowt-agent -ErrorAction SilentlyContinue | ForEach-Object { $_.Id }",
	))
	.await
	.lines()
	.filter_map(|l| l.trim().parse().ok())
	.collect()
}

#[cfg(unix)]
async fn next_agent(vm: &Vm, link: &mut HostLink, other_than: &Address) -> Address {
	let next = timeout(
		STEP,
		link.agent
			.wait_for(|a| a.as_ref().is_some_and(|a| a != other_than)),
	)
	.await;
	match next {
		Ok(Ok(agent)) => agent.clone().expect("an agent"),
		_ => panic!(
			"no new session; the service logged:\n{}",
			guest_log(vm, "service").await
		),
	}
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_windows_agent_runs_as_a_service_on_a_virtio_serial_port() {
	let (Some(vm), Some(socket)) = (Vm::from_env(), std::env::var_os("SBX_WIN_VM_SERIAL")) else {
		eprintln!("skipped: SBX_WIN_VM, SBX_WIN_VM_DIR and SBX_WIN_VM_SERIAL are not set");
		return;
	};
	let _vm = VM_LOCK.lock().await;
	prepare(&vm).await;
	let installed = agent_exe(
		&vm,
		"service install --serial org.remowt.agent --log C:\\Windows\\Temp\\remowt-service.log",
	)
	.await;
	assert!(installed.contains("exit 0"), "{installed}");
	let config = vm.run("sc.exe qc remowt-agent").await;
	eprintln!("{config}");
	assert!(
		config.contains("AUTO_START") && config.contains("LocalSystem"),
		"{config}"
	);
	assert!(
		config.contains("service run --serial=org.remowt.agent"),
		"{config}"
	);

	let rpc = Rpc::<BifConfig>::new(Address::User);
	serve_keepalive(&rpc);
	let stream = tokio::net::UnixStream::connect(&socket)
		.await
		.expect("the serial socket of the run");
	let (reader, writer) = stream.into_split();
	let mut link = connect_host(rpc.clone(), reader, writer);
	let agent = session(&vm, &mut link, "service").await;
	assert!(
		matches!(agent, Address::AgentPrivileged(_)),
		"the service answered as {agent:?}"
	);
	assert_eq!(
		output_of(&rpc, &agent, "whoami").await,
		"nt authority\\system"
	);
	exercise(&rpc, &agent).await;
	let _held = families(&vm, &rpc, &agent, 605, 606).await;

	vm.run(&encoded("Stop-Service remowt-agent")).await;
	sleep(Duration::from_secs(2)).await;
	assert!(
		service_processes(&vm).await.is_empty(),
		"the agent outlived its stopped service"
	);
	assert_eq!(
		pings(&vm, 605).await,
		0,
		"link children outlived the stopped service"
	);
	assert_eq!(
		pings(&vm, 606).await,
		2,
		"detached children died with the service"
	);

	vm.run(&encoded("Start-Service remowt-agent")).await;
	let restarted = next_agent(&vm, &mut link, &agent).await;
	exercise(&rpc, &restarted).await;

	let killed = service_processes(&vm).await;
	assert_eq!(killed.len(), 1, "{killed:?}");
	detached(
		&rpc,
		&restarted,
		detached_cmd(&format!("taskkill /F /PID {}", killed[0])),
	)
	.await;
	let recovered = next_agent(&vm, &mut link, &restarted).await;
	exercise(&rpc, &recovered).await;

	let cleanup = linked(
		&rpc,
		&recovered,
		powershell(
			"Get-CimInstance Win32_Process -Filter \"Name='PING.EXE'\" | Where-Object { $_.CommandLine -match '-n 60[0-9] ' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }",
		),
	)
	.await;
	assert_eq!(status(&cleanup).await, ExitStatus::Code(0));
	assert_eq!(
		pings(&vm, 606).await,
		0,
		"the service's detached children are left"
	);
	drop(link);

	if std::env::var_os("REMOWT_SERVICE_KEEP").is_some() {
		eprintln!("the service stays installed for a boot cycle");
		return;
	}
	uninstall(&vm).await;
	vm.run(&encoded(CLEAN_UP)).await;
}

#[cfg(unix)]
async fn uninstall(vm: &Vm) {
	let removed = agent_exe(vm, "service uninstall").await;
	assert!(removed.contains("exit 0"), "{removed}");
	let query = vm.run("sc.exe query remowt-agent").await;
	assert!(
		query.contains("1060"),
		"the service is still there: {query}"
	);
	assert!(service_processes(vm).await.is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_installed_service_started_with_windows() {
	let (Some(vm), Some(socket), Some(_)) = (
		Vm::from_env(),
		std::env::var_os("SBX_WIN_VM_SERIAL"),
		std::env::var_os("REMOWT_SERVICE_AFTER_BOOT"),
	) else {
		eprintln!(
			"skipped: SBX_WIN_VM, SBX_WIN_VM_DIR, SBX_WIN_VM_SERIAL and REMOWT_SERVICE_AFTER_BOOT are not set"
		);
		return;
	};
	let _vm = VM_LOCK.lock().await;
	let state = vm
		.run(&encoded(
			"$s = Get-Service remowt-agent; \"$($s.Status) $($s.StartType)\"",
		))
		.await;
	eprintln!("after the boot the service is {}", state.trim());
	assert_eq!(state.trim(), "Running Automatic");

	let rpc = Rpc::<BifConfig>::new(Address::User);
	serve_keepalive(&rpc);
	let stream = tokio::net::UnixStream::connect(&socket)
		.await
		.expect("the serial socket of the run");
	let (reader, writer) = stream.into_split();
	let mut link = connect_host(rpc.clone(), reader, writer);
	let agent = session(&vm, &mut link, "service").await;
	assert!(
		matches!(agent, Address::AgentPrivileged(_)),
		"the service answered as {agent:?}"
	);
	assert_eq!(
		output_of(&rpc, &agent, "whoami").await,
		"nt authority\\system"
	);
	drop(link);

	uninstall(&vm).await;
	vm.run(&encoded(CLEAN_UP)).await;
}
