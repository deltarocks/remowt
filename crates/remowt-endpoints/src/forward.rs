use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bifrostlink::Resource;
use remowt_link_shared::generated::remowt::forward::service;
pub use remowt_link_shared::generated::remowt::forward::service::Client as ForwardClient;
pub use remowt_link_shared::generated::remowt::forward::service::Error;
use remowt_link_shared::generated::remowt::forward::{
	BadAddr, ConnectFailed, ListenFailed, TunnelFailed,
};
pub use remowt_link_shared::generated::remowt::forward::{UnixListener, unix_listener};
use remowt_link_shared::iroh_tunnel::DatagramRouter;
use remowt_link_shared::pipe::Pipe;
use remowt_link_shared::{Address, BifConfig};
use std::result::Result;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpStream, UdpSocket};
use tracing::warn;

#[cfg(unix)]
use crate::resume::ResumeId;

fn connect_failed(addr: String, error: std::io::Error) -> Error {
	Error::ConnectFailed(ConnectFailed {
		addr,
		error: error.to_string(),
	})
}

fn listen_failed(path: String, error: std::io::Error) -> ListenFailed {
	ListenFailed {
		path,
		message: error.to_string(),
	}
}

#[cfg(unix)]
struct ListenerHandle {
	resume: ResumeId,
	listener: tokio::net::UnixListener,
	path: String,
}

#[cfg(unix)]
impl Drop for ListenerHandle {
	fn drop(&mut self) {
		let _ = std::fs::remove_file(&self.path);
	}
}

#[cfg(unix)]
impl unix_listener::Server for ListenerHandle {
	fn resume_id(&self) -> Option<Vec<u8>> {
		self.resume.bytes()
	}

	async fn accept(&self, tunnel: Pipe) -> Result<(), unix_listener::Error> {
		let (mut unix, _) = self
			.listener
			.accept()
			.await
			.map_err(|e| listen_failed(self.path.clone(), e))?;
		let mut stream = tunnel.connect().await.map_err(|e| TunnelFailed {
			message: e.to_string(),
		})?;
		tokio::spawn(async move {
			let _ = tokio::io::copy_bidirectional(&mut stream, &mut unix).await;
		});
		Ok(())
	}
}

#[derive(Clone)]
pub struct Forward {
	router: Arc<DatagramRouter>,
	next_session: Arc<AtomicU64>,
}

impl Forward {
	pub fn new(router: Arc<DatagramRouter>) -> Self {
		Self {
			router,
			next_session: Arc::new(AtomicU64::new(0)),
		}
	}
}

impl Forward {
	async fn connect_tcp(&self, tunnel: Pipe, addr: String) -> Result<(), Error> {
		let stream = tunnel.connect().await.map_err(|e| {
			Error::TunnelFailed(TunnelFailed {
				message: e.to_string(),
			})
		})?;
		let tcp = TcpStream::connect(&addr)
			.await
			.map_err(|e| connect_failed(addr, e))?;
		tokio::spawn(async move {
			let mut stream = stream;
			let mut tcp = tcp;
			let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
		});
		Ok(())
	}

	async fn open_udp(&self, addr: String) -> Result<Resource<u64>, Error> {
		let target: SocketAddr = addr
			.parse()
			.map_err(|_| Error::BadAddr(BadAddr { addr: addr.clone() }))?;
		let router = self.router.clone();
		let session = self.next_session.fetch_add(1, Ordering::Relaxed);
		let mut rx = router.register(session);
		let released = router.clone();

		let sockets: Arc<Mutex<HashMap<u64, Arc<UdpSocket>>>> =
			Arc::new(Mutex::new(HashMap::new()));
		tokio::spawn(async move {
			while let Some((sub, payload)) = rx.recv().await {
				let existing = sockets.lock().expect("lock").get(&sub).cloned();
				let sock = match existing {
					Some(s) => s,
					None => {
						let sock = match UdpSocket::bind(unspecified_for(&target)).await {
							Ok(s) => s,
							Err(e) => {
								warn!("udp forward: bind failed: {e}");
								continue;
							}
						};
						if let Err(e) = sock.connect(target).await {
							warn!("udp forward: connect {target} failed: {e}");
							continue;
						}
						let sock = Arc::new(sock);
						sockets.lock().expect("lock").insert(sub, sock.clone());
						// Reply reader: datagrams from the target go back on (session, sub).
						let router = router.clone();
						let reply_sock = sock.clone();
						tokio::spawn(async move {
							let mut buf = vec![0u8; 65535];
							while let Ok(n) = reply_sock.recv(&mut buf).await {
								if router.send(session, sub, &buf[..n]).is_err() {
									break;
								}
							}
						});
						sock
					}
				};
				let _ = sock.send(&payload).await;
			}
			router.unregister(session);
		});

		Ok(Resource::new(session, move || released.unregister(session)))
	}

	#[cfg(unix)]
	async fn connect_unix(&self, tunnel: Pipe, path: String) -> Result<(), Error> {
		let stream = tunnel.connect().await.map_err(|e| {
			Error::TunnelFailed(TunnelFailed {
				message: e.to_string(),
			})
		})?;
		let unix = UnixStream::connect(&path)
			.await
			.map_err(|e| connect_failed(path, e))?;
		tokio::spawn(async move {
			let mut stream = stream;
			let mut unix = unix;
			let _ = tokio::io::copy_bidirectional(&mut stream, &mut unix).await;
		});
		Ok(())
	}

	#[cfg(unix)]
	async fn listen_unix(&self, path: String) -> Result<UnixListener, Error> {
		use std::os::unix::fs::PermissionsExt as _;

		let listener = remowt_link_shared::socket::bind(path.as_ref())
			.map_err(|e| listen_failed(path.clone(), e))?;
		let handle = ListenerHandle {
			resume: ResumeId::new(),
			listener,
			path: path.clone(),
		};
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
			.map_err(|e| listen_failed(path, e))?;
		Ok(UnixListener::new(handle))
	}

	#[cfg(not(unix))]
	async fn listen_unix(&self, path: String) -> Result<UnixListener, Error> {
		Err(listen_failed(
			path,
			std::io::Error::new(
				std::io::ErrorKind::Unsupported,
				"unix sockets are not supported here",
			),
		)
		.into())
	}

	#[cfg(not(unix))]
	async fn connect_unix(&self, _tunnel: Pipe, path: String) -> Result<(), Error> {
		Err(connect_failed(
			path,
			std::io::Error::new(
				std::io::ErrorKind::Unsupported,
				"unix sockets are not supported here",
			),
		))
	}
}

impl service::Server<BifConfig> for Forward {
	async fn connect_tcp(&self, _from: Address, tunnel: Pipe, addr: String) -> Result<(), Error> {
		Forward::connect_tcp(self, tunnel, addr).await
	}
	async fn open_udp(&self, _from: Address, addr: String) -> Result<Resource<u64>, Error> {
		Forward::open_udp(self, addr).await
	}
	async fn connect_unix(&self, _from: Address, tunnel: Pipe, path: String) -> Result<(), Error> {
		Forward::connect_unix(self, tunnel, path).await
	}
	async fn listen_unix(&self, _from: Address, path: String) -> Result<UnixListener, Error> {
		Forward::listen_unix(self, path).await
	}
}

fn unspecified_for(target: &SocketAddr) -> SocketAddr {
	match target {
		SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
		SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
	}
}
