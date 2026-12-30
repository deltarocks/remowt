use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::Rpc;
use remowt_link_shared::generated::remowt::compositor::{
	Gpu, Keyboard, Mode, ScreenSize, Session, SessionSpec, service,
};
use remowt_link_shared::port::child_port;
use remowt_link_shared::{Address, BifConfig, ConnId, link};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

pub const STEP: Duration = Duration::from_secs(20);

pub struct Agent {
	pub process: Child,
	pub rpc: Rpc<BifConfig>,
	pub address: Address,
}

impl Agent {
	pub async fn start(runtime: &Path) -> Self {
		let command = Command::new(env!("CARGO_BIN_EXE_remowt-agent"));
		Self::start_by(command, runtime).await
	}

	pub async fn start_by(command: Command, runtime: &Path) -> Self {
		Self::start_as(command, &["--local"], runtime).await
	}

	pub async fn start_as(mut command: Command, role: &[&str], runtime: &Path) -> Self {
		let id = ConnId::generate();
		let mut process = command
			.arg("real-agent")
			.args(role)
			.args(["--id", &id.to_string()])
			.env("XDG_RUNTIME_DIR", runtime)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.expect("the agent starts");
		let stdin = process.stdin.take().expect("piped");
		let stdout = process.stdout.take().expect("piped");
		let rpc = Rpc::<BifConfig>::new(Address::User);
		let address = Address::Agent(id);
		link::reach(&rpc, child_port(stdout, stdin), &address)
			.await
			.expect("linked");
		Self {
			process,
			rpc,
			address,
		}
	}

	pub fn compositor(&self) -> service::Client<BifConfig> {
		service::Client::new(self.rpc.remote(self.address.clone()))
	}

	pub async fn ensure(&self, spec: SessionSpec) -> Session {
		timeout(STEP, self.compositor().ensure(spec))
			.await
			.expect("in time")
			.expect("a session")
	}
}

pub fn spec(name: &str, (width, height): (u16, u16)) -> SessionSpec {
	SessionSpec {
		name: name.to_owned(),
		mode: Mode::Vnc,
		size: ScreenSize { width, height },
		keyboard: Keyboard {
			rules: None,
			model: None,
			layout: None,
			variant: None,
			options: None,
		},
		gpu: Gpu::None,
	}
}

pub struct Runtime(pub tempfile::TempDir);

impl Runtime {
	pub fn new() -> Self {
		Self(remowt_link_shared::socket::private_dir("remowt-test.").expect("tempdir"))
	}

	pub fn path(&self) -> &Path {
		self.0.path()
	}

	pub fn session(&self, name: &str) -> PathBuf {
		self.path().join("remowt-gui").join(format!("{name}.d"))
	}

	pub fn processes(&self) -> Vec<u32> {
		let here = self.path().to_str().expect("utf8");
		let mut found: Vec<u32> = std::fs::read_dir("/proc")
			.expect("proc")
			.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
			.filter(|pid| {
				std::fs::read(format!("/proc/{pid}/cmdline"))
					.is_ok_and(|line| String::from_utf8_lossy(&line).contains(here))
			})
			.collect();
		found.sort_unstable();
		found
	}

	pub async fn emptied(&self) -> bool {
		timeout(STEP, async {
			while !self.processes().is_empty() {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.is_ok()
	}
}

impl Drop for Runtime {
	fn drop(&mut self) {
		for pid in self.processes() {
			kill(pid, "-9");
		}
	}
}

pub fn kill(pid: u32, signal: &str) {
	let _ = std::process::Command::new("kill")
		.args([signal, &pid.to_string()])
		.status();
}
