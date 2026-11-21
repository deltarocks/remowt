use std::sync::{Arc, Mutex};

use camino::Utf8PathBuf;
use iroh::{Endpoint, EndpointId, SecretKey};
pub use remowt_link_shared::generated::remowt::iroh_tunnel::Error;
use remowt_link_shared::generated::remowt::iroh_tunnel::service;
pub use remowt_link_shared::generated::remowt::iroh_tunnel::service::Client as IrohTunnelClient;
use remowt_link_shared::iroh_tunnel::{SshTransport, TunnelDialer, build_endpoint};
use remowt_link_shared::{Address, BifConfig};
use std::result::Result;
use tokio::net::UnixStream;
use tracing::{debug, warn};

#[derive(Clone)]
pub struct IrohTunnel {
	dialer: Arc<TunnelDialer>,
	endpoint: Arc<Mutex<Option<Endpoint>>>,
	transport: Arc<Mutex<Option<Arc<SshTransport>>>>,
}

impl IrohTunnel {
	pub fn new(dialer: Arc<TunnelDialer>) -> Self {
		Self {
			dialer,
			endpoint: Arc::new(Mutex::new(None)),
			transport: Arc::new(Mutex::new(None)),
		}
	}
}

impl IrohTunnel {
	async fn setup(
		&self,
		client_id: EndpointId,
		xport_socket: Utf8PathBuf,
	) -> Result<EndpointId, Error> {
		let stream = UnixStream::connect(&xport_socket)
			.await
			.map_err(|e| Error::Pipe(e.to_string()))?;

		let secret = SecretKey::generate();
		let agent_id = secret.public();
		let (ep, transport) = build_endpoint(secret, stream, client_id, true)
			.await
			.map_err(|e| Error::Iroh(e.to_string()))?;
		*self.transport.lock().expect("not poisoned") = Some(transport);

		let dialer = self.dialer.clone();
		let accept_ep = ep.clone();
		tokio::spawn(async move {
			while let Some(incoming) = accept_ep.accept().await {
				let dialer = dialer.clone();
				match incoming.accept() {
					Ok(accepting) => {
						tokio::spawn(async move {
							match accepting.await {
								Ok(conn) => {
									if conn.remote_id() != client_id {
										warn!("iroh: rejecting connection from unexpected peer");
										conn.close(0u32.into(), b"unexpected peer");
										return;
									}
									debug!("iroh tunnel connection accepted");
									remowt_link_shared::iroh_tunnel::spawn_path_logger(
										conn.clone(),
										"agent",
									);
									dialer.set_conn(conn);
								}
								Err(e) => warn!("iroh accept failed: {e}"),
							}
						});
					}
					Err(e) => warn!("iroh incoming rejected: {e}"),
				}
			}
		});

		let previous = self.endpoint.lock().expect("not poisoned").replace(ep);
		if let Some(previous) = previous {
			debug!("replacing the previous iroh endpoint");
			tokio::spawn(async move { previous.close().await });
		}

		Ok(agent_id)
	}

	async fn reattach(&self, xport_socket: Utf8PathBuf) -> Result<(), Error> {
		let transport = self
			.transport
			.lock()
			.expect("not poisoned")
			.clone()
			.ok_or_else(|| Error::Iroh("iroh endpoint is not set up".to_owned()))?;
		if !self.dialer.has_live_conn() {
			return Err(Error::Iroh("iroh connection is closed".to_owned()));
		}
		let stream = UnixStream::connect(&xport_socket)
			.await
			.map_err(|e| Error::Pipe(e.to_string()))?;
		transport.swap_stream(stream);
		debug!("iroh ssh transport reattached");
		Ok(())
	}
}

impl service::Server<BifConfig> for IrohTunnel {
	async fn setup(
		&self,
		_from: Address,
		client_id: EndpointId,
		xport_socket: Utf8PathBuf,
	) -> Result<Result<EndpointId, Error>, remowt_link_shared::Error> {
		Ok(IrohTunnel::setup(self, client_id, xport_socket).await)
	}
	async fn reattach(
		&self,
		_from: Address,
		xport_socket: Utf8PathBuf,
	) -> Result<Result<(), Error>, remowt_link_shared::Error> {
		Ok(IrohTunnel::reattach(self, xport_socket).await)
	}
}
