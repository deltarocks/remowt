use anyhow::{Result, anyhow};
use bifrostlink::Remote;
use remowt_endpoints::pty::{PtyClient, ShellId, ShellSpec};
use remowt_endpoints::subprocess::ExitStatus;
use remowt_link_shared::BifConfig;
use remowt_link_shared::pipe::PipeStream;

use crate::Remowt;

pub struct RemowtShell {
	pub id: ShellId,
	pub stream: PipeStream,
	remote: Remote<BifConfig>,
}
impl RemowtShell {
	pub fn resizer(&self) -> RemowtShellResizer {
		RemowtShellResizer {
			remote: self.remote.clone(),
			id: self.id,
		}
	}

	pub fn waiter(&self) -> RemowtShellWaiter {
		RemowtShellWaiter {
			remote: self.remote.clone(),
			id: self.id,
		}
	}
}

#[derive(Clone)]
pub struct RemowtShellResizer {
	remote: Remote<BifConfig>,
	id: ShellId,
}

impl RemowtShellResizer {
	pub async fn resize(&self, cols: u16, rows: u16) -> Result<()> {
		PtyClient::new(self.remote.clone())
			.resize(self.id, cols, rows)
			.await?
			.map_err(|e| anyhow!("failed to resize remote shell: {e}"))
	}
}

#[derive(Clone)]
pub struct RemowtShellWaiter {
	remote: Remote<BifConfig>,
	id: ShellId,
}

impl RemowtShellWaiter {
	pub async fn wait(&self) -> Result<ExitStatus> {
		PtyClient::new(self.remote.clone())
			.wait_shell(self.id)
			.await?
			.map_err(|e| anyhow!("failed to wait for remote shell: {e}"))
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
		let id = PtyClient::new(remote.clone())
			.open_shell(tunnel, term.to_owned(), cols, rows)
			.await?
			.map_err(|e| anyhow!("agent failed to open shell: {e}"))?;
		let stream = forwarded.accept().await?;

		Ok(RemowtShell { id, stream, remote })
	}

	pub async fn open_shell_with(&self, spec: ShellSpec, escalate: bool) -> Result<RemowtShell> {
		let remote = self.shell_remote(escalate).await?;
		let (tunnel, forwarded) = self.pipe(escalate, "shell").await?;
		let id = PtyClient::new(remote.clone())
			.open_shell_with(tunnel, spec)
			.await?
			.map_err(|e| anyhow!("agent failed to open shell: {e}"))?;
		let stream = forwarded.accept().await?;

		Ok(RemowtShell { id, stream, remote })
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::path::PathBuf;
	use std::process::Stdio;
	use std::time::Duration;

	use bifrostlink::Rtt;
	use camino::Utf8PathBuf;
	use remowt_endpoints::pty::ShellSpec;
	use remowt_link_shared::port::child_port;
	use remowt_link_shared::session_cookie::SessionCookie;
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	use tokio::time::timeout;

	use super::RemowtShell;
	use crate::{AgentBundle, PrivilegedLink, Remowt};

	const STEP: Duration = Duration::from_secs(20);

	fn agent_binary() -> PathBuf {
		let path = std::env::var_os("REMOWT_TEST_AGENT")
			.map(PathBuf::from)
			.unwrap_or_else(|| {
				PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/debug/remowt-agent")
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
		remowt
			.0
			.rpc
			.add_direct(remowt.privileged_agent(), child_port(stdout, stdin), Rtt(0))
			.expect("fresh link");
		*remowt.0.elevated.lock().await = Some(PrivilegedLink {
			sock: Utf8PathBuf::from("/nonexistent"),
			cookie: SessionCookie::generate(),
		});

		let plain = timeout(STEP, remowt.open_shell_with(spec(), false))
			.await
			.expect("in time")
			.expect("plain shell");
		let escalated = timeout(STEP, remowt.open_shell_with(spec(), true))
			.await
			.expect("in time")
			.expect("escalated shell");
		assert_eq!(
			plain.id, escalated.id,
			"each agent numbers its shells from 0"
		);

		timeout(STEP, escalated.resizer().resize(132, 50))
			.await
			.expect("in time")
			.expect("resized");
		assert_eq!(size_seen(escalated).await, "50 132");
		assert_eq!(size_seen(plain).await, "24 80");
	}
}
