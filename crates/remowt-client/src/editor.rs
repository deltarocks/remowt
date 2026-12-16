use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bifrostlink::Resource;
use remowt_endpoints::forward::ForwardClient;
use remowt_link_shared::BifConfig;
use remowt_link_shared::editor::{EditorBackend, Error};
use remowt_link_shared::generated::remowt::editor::EditorFailed;
use tokio::net::{TcpListener, UdpSocket, UnixListener};
use tracing::error;

use crate::Remowt;

pub struct SshEditor {
	pub conn: Remowt,
}
impl EditorBackend for SshEditor {
	async fn open_editor(&self, socket_path: String) -> Result<(), Error> {
		let local = std::env::temp_dir().join(format!("remowt-nvim-{}.sock", uuid::Uuid::new_v4()));
		let _ = std::fs::remove_file(&local);
		let listener = UnixListener::bind(&local).map_err(|e| {
			Error::EditorFailed(EditorFailed {
				message: e.to_string(),
			})
		})?;

		let conn = self.conn.clone();
		let forward = tokio::spawn(async move {
			loop {
				let Ok((mut stream, _)) = listener.accept().await else {
					break;
				};
				let conn = conn.clone();
				let remote = socket_path.clone();
				tokio::spawn(async move {
					// Rides the iroh fast tunnel when established, else an
					// ssh-forwarded unix socket.
					let (tunnel, forwarded) = match conn.pipe(false, "editor").await {
						Ok(v) => v,
						Err(e) => {
							error!("editor: bind tunnel failed: {e}");
							return;
						}
					};
					let fclient: ForwardClient<BifConfig> = conn.endpoints();
					match fclient.connect_unix(tunnel, remote).await {
						Ok(()) => {}
						Err(e) => {
							error!("editor: agent connect_unix failed: {e}");
							return;
						}
					}
					match forwarded.accept().await {
						Ok(mut remote) => {
							let _ = tokio::io::copy_bidirectional(&mut stream, &mut remote).await;
						}
						Err(e) => error!("editor: accept tunnel failed: {e}"),
					}
				});
			}
		});

		let status = tokio::process::Command::new("neovide")
			.arg("--no-fork")
			.arg("--server")
			.arg(&local)
			.status()
			.await
			.map_err(|e| {
				Error::EditorFailed(EditorFailed {
					message: format!("spawning neovide: {e}"),
				})
			});

		forward.abort();
		let _ = std::fs::remove_file(&local);

		match status? {
			s if s.success() => Ok(()),
			s => Err(Error::EditorFailed(EditorFailed {
				message: format!("neovide exited with {s}"),
			})),
		}
	}

	async fn expose_tcp(&self, addr: String) -> Result<Resource<u16>, Error> {
		let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| {
			Error::EditorFailed(EditorFailed {
				message: e.to_string(),
			})
		})?;
		let local = listener
			.local_addr()
			.map_err(|e| {
				Error::EditorFailed(EditorFailed {
					message: e.to_string(),
				})
			})?
			.port();

		let conn = self.conn.clone();
		let accepting = tokio::spawn(async move {
			loop {
				let Ok((mut tcp, _)) = listener.accept().await else {
					break;
				};
				let conn = conn.clone();
				let addr = addr.clone();
				tokio::spawn(async move {
					let (tunnel, forwarded) = match conn.pipe(false, "forward").await {
						Ok(v) => v,
						Err(e) => {
							error!("forward: bind tunnel failed: {e}");
							return;
						}
					};
					let fclient: ForwardClient<BifConfig> = conn.endpoints();
					match fclient.connect_tcp(tunnel, addr).await {
						Ok(()) => {}
						Err(e) => {
							error!("forward: agent connect_tcp failed: {e}");
							return;
						}
					}
					match forwarded.accept().await {
						Ok(mut stream) => {
							let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
						}
						Err(e) => error!("forward: accept tunnel failed: {e}"),
					}
				});
			}
		});

		Ok(Resource::new(local, move || accepting.abort()))
	}

	async fn expose_udp(&self, addr: String) -> Result<Resource<u16>, Error> {
		let router = self.conn.datagram_router();

		let fclient: ForwardClient<BifConfig> = self.conn.endpoints();
		let held = fclient.open_udp(addr).await.map_err(|e| {
			Error::EditorFailed(EditorFailed {
				message: format!("agent open_udp: {e}"),
			})
		})?;

		let sock = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).await.map_err(|e| {
			Error::EditorFailed(EditorFailed {
				message: e.to_string(),
			})
		})?);
		let local = sock
			.local_addr()
			.map_err(|e| {
				Error::EditorFailed(EditorFailed {
					message: e.to_string(),
				})
			})?
			.port();

		let sub_for_source: Arc<Mutex<HashMap<SocketAddr, u64>>> =
			Arc::new(Mutex::new(HashMap::new()));
		let source_for_sub: Arc<Mutex<HashMap<u64, SocketAddr>>> =
			Arc::new(Mutex::new(HashMap::new()));
		let next_sub = Arc::new(AtomicU64::new(0));
		let session = *held;
		let mut rx = router.register(session);

		let up_sock = sock.clone();
		let up_router = router.clone();
		let down_source_for_sub = source_for_sub.clone();
		let up = tokio::spawn(async move {
			let mut buf = vec![0u8; 65535];
			loop {
				let (n, src) = match up_sock.recv_from(&mut buf).await {
					Ok(v) => v,
					Err(_) => break,
				};
				let sub = {
					let mut by_src = sub_for_source.lock().expect("lock");
					if let Some(&sub) = by_src.get(&src) {
						sub
					} else {
						let sub = next_sub.fetch_add(1, Ordering::Relaxed);
						by_src.insert(src, sub);
						source_for_sub.lock().expect("lock").insert(sub, src);
						sub
					}
				};
				if up_router.send(session, sub, &buf[..n]).is_err() {
					break;
				}
			}
			up_router.unregister(session);
			drop(held);
		});

		let down_sock = sock.clone();
		let down = tokio::spawn(async move {
			while let Some((sub, payload)) = rx.recv().await {
				let dst = down_source_for_sub.lock().expect("lock").get(&sub).copied();
				if let Some(dst) = dst {
					let _ = down_sock.send_to(&payload, dst).await;
				}
			}
		});

		Ok(Resource::new(local, move || {
			up.abort();
			down.abort();
		}))
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::path::PathBuf;
	use std::time::Duration;

	use remowt_link_shared::editor::EditorBackend as _;
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	use tokio::net::{TcpListener, TcpStream};
	use tokio::time::{sleep, timeout};

	use super::SshEditor;
	use crate::{AgentBundle, Remowt};

	const STEP: Duration = Duration::from_secs(20);

	async fn local() -> (Remowt, tempfile::TempDir) {
		let agent = std::env::var_os("REMOWT_TEST_AGENT")
			.map(PathBuf::from)
			.unwrap_or_else(|| {
				PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/remowt-agent")
			});
		assert!(agent.is_file(), "build remowt-agent first");
		let dir = tempfile::tempdir().expect("tempdir");
		let arch = std::env::consts::ARCH;
		std::fs::write(dir.path().join("hashes"), format!("{arch} test\n")).expect("hashes");
		std::os::unix::fs::symlink(&agent, dir.path().join(format!("remowt-agent-{arch}")))
			.expect("symlink");
		let bundle = AgentBundle::from_dir(dir.path()).expect("bundle");
		let remowt = Remowt::connect_local(&bundle, "test".to_owned())
			.await
			.expect("local agent");
		(remowt, dir)
	}

	#[tokio::test]
	async fn a_released_tcp_forward_stops_accepting() {
		let (remowt, _dir) = local().await;
		let echo = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
		let target = echo.local_addr().expect("addr");
		tokio::spawn(async move {
			while let Ok((mut stream, _)) = echo.accept().await {
				tokio::spawn(async move {
					let (mut r, mut w) = stream.split();
					let _ = tokio::io::copy(&mut r, &mut w).await;
				});
			}
		});
		let editor = SshEditor { conn: remowt };
		let exposed = timeout(STEP, editor.expose_tcp(target.to_string()))
			.await
			.expect("in time")
			.expect("exposed");
		let port = *exposed;
		let mut stream = TcpStream::connect(("127.0.0.1", port))
			.await
			.expect("connected");
		stream.write_all(b"ping").await.expect("write");
		let mut pong = [0u8; 4];
		timeout(STEP, stream.read_exact(&mut pong))
			.await
			.expect("in time")
			.expect("read");
		assert_eq!(&pong, b"ping");

		drop(exposed);
		timeout(STEP, async {
			while TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the released forward stopped accepting");
	}
}
