use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bifrostlink::Resource;
use remowt_link_shared::generated::remowt::forward::service;
pub use remowt_link_shared::generated::remowt::forward::service::Client as ForwardClient;
pub use remowt_link_shared::generated::remowt::forward::service::Error;
use remowt_link_shared::generated::remowt::forward::{BadAddr, ConnectFailed, TunnelFailed};
use remowt_link_shared::iroh_tunnel::DatagramRouter;
use remowt_link_shared::pipe::Pipe;
use remowt_link_shared::{Address, BifConfig};
use std::result::Result;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpStream, UdpSocket};
use tracing::warn;

fn connect_failed(addr: String, error: std::io::Error) -> Error {
	Error::ConnectFailed(ConnectFailed {
		addr,
		error: error.to_string(),
	})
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
}

fn unspecified_for(target: &SocketAddr) -> SocketAddr {
	match target {
		SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
		SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
	}
}
