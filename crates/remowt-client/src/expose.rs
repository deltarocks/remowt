use std::future::Future;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use bifrostlink::RpcError;
use camino::Utf8Path;
use remowt_endpoints::forward::{ForwardClient, UnixListener, unix_listener};
use remowt_link_shared::BifConfig;
use remowt_link_shared::pipe::PipeStream;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error};

use crate::Remowt;
use crate::outage::Outage;

pub struct ExposedUnix(JoinHandle<()>);

impl Drop for ExposedUnix {
	fn drop(&mut self) {
		self.0.abort();
	}
}

impl Remowt {
	pub async fn expose_unix<F, C>(&self, remote: &Utf8Path, connected: F) -> Result<ExposedUnix>
	where
		F: Fn(PipeStream) -> C + Send + Sync + 'static,
		C: Future<Output = ()> + Send + 'static,
	{
		let client: ForwardClient<BifConfig> = self.endpoints();
		let listener = client
			.listen_unix(remote.to_string())
			.await
			.map_err(|e| anyhow!("agent failed to listen: {e}"))?;
		Ok(ExposedUnix(tokio::spawn(serve(
			self.clone(),
			listener,
			connected,
		))))
	}
}

async fn serve<F, C>(remowt: Remowt, listener: UnixListener, connected: F)
where
	F: Fn(PipeStream) -> C + Send + Sync + 'static,
	C: Future<Output = ()> + Send + 'static,
{
	let connected = Arc::new(connected);
	let mut connections = JoinSet::new();
	let mut outage = Outage::default();
	loop {
		while connections.try_join_next().is_some() {}
		let (tunnel, forwarded) = match remowt.pipe(false, "expose").await {
			Ok(pipe) => pipe,
			Err(e) => {
				if outage.passes(&RpcError::Disconnected).await {
					continue;
				}
				error!("expose: bind tunnel failed: {e}");
				return;
			}
		};
		match listener.accept(tunnel).await {
			Ok(()) => outage.over(),
			Err(unix_listener::Error::Rpc(e)) if outage.passes(&e).await => continue,
			Err(unix_listener::Error::TunnelFailed(e)) => {
				error!("expose: {e}");
				continue;
			}
			Err(e) => {
				debug!("expose: remote listener ended: {e}");
				return;
			}
		}
		let connected = connected.clone();
		connections.spawn(async move {
			match forwarded.accept().await {
				Ok(stream) => connected(stream).await,
				Err(e) => error!("expose: accept tunnel failed: {e}"),
			}
		});
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::time::Duration;

	use camino::Utf8PathBuf;
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	use tokio::net::UnixStream;
	use tokio::time::{sleep, timeout};

	use crate::testing::local;

	const STEP: Duration = Duration::from_secs(20);

	#[tokio::test]
	async fn an_exposed_socket_serves_many_connections_until_dropped() {
		let (remowt, _bundle) = local().await;
		let dir = remowt_link_shared::socket::private_dir("remowt-test.").expect("tempdir");
		let remote = Utf8PathBuf::try_from(dir.path().join("remote.sock")).expect("utf8");
		let echo = |stream| async move {
			let (mut r, mut w) = tokio::io::split(stream);
			let _ = tokio::io::copy(&mut r, &mut w).await;
		};

		let exposed = timeout(STEP, remowt.expose_unix(&remote, echo))
			.await
			.expect("in time")
			.expect("exposed");
		let mut held = Vec::new();
		for message in [b"one", b"two"] {
			let mut stream = UnixStream::connect(&remote).await.expect("connected");
			stream.write_all(message).await.expect("write");
			let mut answer = [0u8; 3];
			timeout(STEP, stream.read_exact(&mut answer))
				.await
				.expect("in time")
				.expect("read");
			assert_eq!(&answer, message);
			held.push(stream);
		}

		drop(exposed);
		for mut stream in held {
			let read = timeout(STEP, stream.read(&mut [0u8; 1]))
				.await
				.expect("in time");
			assert!(matches!(read, Ok(0) | Err(_)));
		}
		timeout(STEP, async {
			while remote.exists() {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the remote socket was removed");
	}
}
