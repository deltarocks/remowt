use anyhow::{Result, anyhow};
use bifrostlink::Remote;
use remowt_endpoints::pty::{PtyClient, Shell, ShellSpec};
use remowt_endpoints::subprocess::ExitStatus;
use remowt_link_shared::BifConfig;
use remowt_link_shared::generated::remowt::pty::shell;
use remowt_link_shared::pipe::PipeStream;

use crate::Remowt;
use crate::outage::Outage;

pub struct RemowtShell {
	pub stream: PipeStream,
	shell: Shell,
}
impl RemowtShell {
	pub fn resizer(&self) -> RemowtShellResizer {
		RemowtShellResizer {
			shell: self.shell.clone(),
		}
	}

	pub fn waiter(&self) -> RemowtShellWaiter {
		RemowtShellWaiter {
			shell: self.shell.clone(),
		}
	}
}

#[derive(Clone)]
pub struct RemowtShellResizer {
	shell: Shell,
}

impl RemowtShellResizer {
	pub async fn resize(&self, cols: u16, rows: u16) -> Result<()> {
		let mut outage = Outage::default();
		loop {
			return match self.shell.resize(cols, rows).await {
				Err(shell::Error::Rpc(e)) if outage.passes(&e).await => continue,
				result => result.map_err(|e| anyhow!("failed to resize remote shell: {e}")),
			};
		}
	}
}

#[derive(Clone)]
pub struct RemowtShellWaiter {
	shell: Shell,
}

impl RemowtShellWaiter {
	pub async fn wait(&self) -> Result<ExitStatus> {
		let mut outage = Outage::default();
		loop {
			return match self.shell.wait().await {
				Err(shell::Error::Rpc(e)) if outage.passes(&e).await => continue,
				result => result.map_err(|e| anyhow!("failed to wait for remote shell: {e}")),
			};
		}
	}
}

impl Remowt {
	async fn shell_remote(&self, escalate: bool) -> Result<Remote<BifConfig>> {
		if escalate {
			self.run0_endpoints().await
		} else {
			Ok(self.endpoints())
		}
	}

	pub async fn open_shell(
		&self,
		term: &str,
		cols: u16,
		rows: u16,
		escalate: bool,
	) -> Result<RemowtShell> {
		let remote = self.shell_remote(escalate).await?;
		let (tunnel, forwarded) = self.pipe(escalate, "shell").await?;
		let shell = PtyClient::new(remote)
			.open_shell(tunnel, term.to_owned(), cols, rows)
			.await
			.map_err(|e| anyhow!("agent failed to open shell: {e}"))?;
		let stream = forwarded.accept().await?;

		Ok(RemowtShell { stream, shell })
	}

	pub async fn open_shell_with(&self, spec: ShellSpec, escalate: bool) -> Result<RemowtShell> {
		let remote = self.shell_remote(escalate).await?;
		let (tunnel, forwarded) = self.pipe(escalate, "shell").await?;
		let shell = PtyClient::new(remote)
			.open_shell_with(tunnel, spec)
			.await
			.map_err(|e| anyhow!("agent failed to open shell: {e}"))?;
		let stream = forwarded.accept().await?;

		Ok(RemowtShell { stream, shell })
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::path::PathBuf;
	use std::process::Stdio;
	use std::time::Duration;

	use camino::Utf8PathBuf;
	use remowt_endpoints::pty::ShellSpec;
	use remowt_link_shared::link::{self, KeyPair};
	use remowt_link_shared::port::child_port;
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	use tokio::time::timeout;

	use super::RemowtShell;
	use crate::{AgentBundle, PrivilegedLink, Remowt};

	const STEP: Duration = Duration::from_secs(20);

	fn agent_binary() -> PathBuf {
		let path = std::env::var_os("REMOWT_TEST_AGENT")
			.map(PathBuf::from)
			.unwrap_or_else(|| {
				PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/remowt-agent")
			});
		assert!(
			path.is_file(),
			"{} is missing: build remowt-agent first, or set REMOWT_TEST_AGENT",
			path.display()
		);
		path
	}

	fn spec() -> ShellSpec {
		ShellSpec {
			program: Some("sh".to_owned()),
			args: vec!["-c".to_owned(), "read line; stty size".to_owned()],
			env: vec![],
			env_clear: false,
			cwd: None,
			term: "xterm-256color".to_owned(),
			cols: 80,
			rows: 24,
		}
	}

	async fn size_seen(shell: RemowtShell) -> String {
		let mut stream = shell.stream;
		stream.write_all(b"go\n").await.expect("write");
		let mut out = Vec::new();
		timeout(STEP, stream.read_to_end(&mut out))
			.await
			.expect("the shell ended in time")
			.expect("read");
		String::from_utf8_lossy(&out)
			.lines()
			.last()
			.unwrap_or_default()
			.trim()
			.to_owned()
	}

	#[tokio::test]
	async fn an_escalated_shell_is_resized_on_the_agent_that_owns_it() {
		let agent = agent_binary();
		let dir = tempfile::tempdir().expect("tempdir");
		let arch = std::env::consts::ARCH;
		std::fs::write(dir.path().join("hashes"), format!("{arch} test\n")).expect("hashes");
		std::os::unix::fs::symlink(&agent, dir.path().join(format!("remowt-agent-{arch}")))
			.expect("symlink");
		let bundle = AgentBundle::from_dir(dir.path()).expect("bundle");
		let remowt = Remowt::connect_local(&bundle, "test".to_owned())
			.await
			.expect("local agent");

		let mut privileged = tokio::process::Command::new(&agent)
			.args([
				"real-agent",
				"--id",
				&remowt.0.id.to_string(),
				"--privileged",
				"--local",
			])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.expect("privileged agent");
		let stdin = privileged.stdin.take().expect("piped");
		let stdout = privileged.stdout.take().expect("piped");
		let agent = remowt.privileged_agent();
		link::reach(&remowt.0.rpc, child_port(stdout, stdin), &agent)
			.await
			.expect("linked");
		*remowt.0.elevated.lock().await = Some(PrivilegedLink {
			sock: Utf8PathBuf::from("/nonexistent"),
			key: KeyPair::generate(),
			agent_key: KeyPair::generate().public(),
		});

		let plain = timeout(STEP, remowt.open_shell_with(spec(), false))
			.await
			.expect("in time")
			.expect("plain shell");
		let escalated = timeout(STEP, remowt.open_shell_with(spec(), true))
			.await
			.expect("in time")
			.expect("escalated shell");
		timeout(STEP, escalated.resizer().resize(132, 50))
			.await
			.expect("in time")
			.expect("resized");
		assert_eq!(size_seen(escalated).await, "50 132");
		assert_eq!(size_seen(plain).await, "24 80");
	}
}
