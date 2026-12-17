use anyhow::{Result, anyhow};
use camino::Utf8PathBuf;
use remowt_endpoints::fs::{FsClient, WriteSpec};
use remowt_link_shared::BifConfig;
use tokio::io::{AsyncRead, AsyncWriteExt as _};

use crate::Remowt;

pub struct WriteOptions {
	pub path: Utf8PathBuf,
	pub mode: Option<u32>,
	pub parents: Option<u32>,
}

impl Remowt {
	pub async fn write_file(
		&self,
		opts: WriteOptions,
		mut data: impl AsyncRead + Unpin,
	) -> Result<()> {
		let WriteOptions {
			path,
			mode,
			parents,
		} = opts;
		let fs: FsClient<BifConfig> = self.endpoints();
		let (pipe, accept) = self.read_pipe(false, "write").await?;
		let write = fs
			.write_file(
				WriteSpec {
					path: path.clone(),
					mode,
					parents,
				},
				pipe,
			)
			.await
			.map_err(|e| anyhow!("agent refused to write {path}: {e}"))?;
		let mut stream = accept.accept().await?;
		let len = match tokio::io::copy(&mut data, &mut stream).await {
			Ok(len) => len,
			Err(e) => {
				stream.abort(format!("source read failed: {e}"));
				return Err(e.into());
			}
		};
		stream.shutdown().await?;
		write
			.finish(len)
			.await
			.map_err(|e| anyhow!("agent failed to write {path}: {e}"))
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::os::unix::fs::PermissionsExt as _;
	use std::time::Duration;

	use camino::Utf8PathBuf;
	use tokio::time::timeout;

	use super::WriteOptions;
	use crate::testing::local;

	#[tokio::test]
	async fn a_file_is_written_from_a_reader() {
		let (remowt, _bundle) = local().await;
		let dir = tempfile::tempdir().expect("tempdir");
		let path = Utf8PathBuf::try_from(dir.path().join("state/secret.json")).expect("utf8");
		timeout(
			Duration::from_secs(20),
			remowt.write_file(
				WriteOptions {
					path: path.clone(),
					mode: Some(0o600),
					parents: Some(0o700),
				},
				&b"{\"token\":\"x\"}"[..],
			),
		)
		.await
		.expect("in time")
		.expect("written");
		assert_eq!(std::fs::read(&path).expect("read"), b"{\"token\":\"x\"}");
		assert_eq!(
			std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
			0o600
		);
	}
}
