use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use bifrostlink::Resource;
use camino::Utf8PathBuf;
use remowt_endpoints::forward::ForwardClient;
use remowt_endpoints::fs::FsClient;
use remowt_link_shared::BifConfig;
use remowt_link_shared::pipe::PipeStream;
use tokio::io::AsyncReadExt as _;
use tokio::time::timeout;

use crate::{Remowt, RemowtChild, SpawnOptions, StderrMode, StdioMode};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_NAME: usize = 256;

/// A compositor on the agent's machine, which ends when this is dropped.
pub struct RemoteCompositor {
	pub display: String,
	pub windows: PipeStream,
	_child: RemowtChild,
	_dir: Resource<Utf8PathBuf>,
}

impl Remowt {
	pub async fn start_compositor(&self) -> Result<RemoteCompositor> {
		let fs: FsClient<BifConfig> = self.endpoints();
		let dir = fs
			.mktemp_dir()
			.await
			.map_err(|e| anyhow!("agent failed to create a directory: {e}"))?;
		let socket = dir.join("windows.sock");
		let mut child = self
			.spawn(SpawnOptions {
				program: self.agent_path()?,
				args: vec![
					"compositor".to_owned(),
					"--windows".to_owned(),
					socket.to_string(),
				],
				stdout: StdioMode::Pipe,
				stderr: StderrMode::Inherit,
				..Default::default()
			})
			.await
			.context("starting the compositor")?;
		let stdout = child.stdout.as_mut().expect("piped");
		let display = timeout(START_TIMEOUT, read_line(stdout))
			.await
			.context("the compositor did not start in time")??;

		let (tunnel, accept) = self.pipe(false, "windows").await?;
		let forward: ForwardClient<BifConfig> = self.endpoints();
		forward
			.connect_unix(tunnel, socket.into_string())
			.await
			.map_err(|e| anyhow!("connecting to the compositor: {e}"))?;
		Ok(RemoteCompositor {
			display,
			windows: accept.accept().await?,
			_child: child,
			_dir: dir,
		})
	}
}

async fn read_line(from: &mut PipeStream) -> Result<String> {
	let mut line = Vec::new();
	loop {
		let mut byte = [0];
		let read = from.read(&mut byte).await?;
		ensure!(read != 0, "the compositor exited before it was ready");
		if byte == *b"\n" {
			return Ok(String::from_utf8(line)?);
		}
		ensure!(
			line.len() < MAX_NAME,
			"the compositor printed an endless name"
		);
		line.push(byte[0]);
	}
}
