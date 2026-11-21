use std::sync::{Arc, Mutex};
use std::time::Duration;

use bifrostlink::{Rpc, WeakRpc};
use iroh::{Endpoint, EndpointId, SecretKey};
pub use remowt_link_shared::generated::remowt::iroh_tunnel::Error;
use remowt_link_shared::generated::remowt::iroh_tunnel::service;
pub use remowt_link_shared::generated::remowt::iroh_tunnel::service::Client as IrohTunnelClient;
use remowt_link_shared::iroh_tunnel::{
	IrohEndpointAddr, TunnelDialer, addr_to_wire, build_endpoint,
};
use remowt_link_shared::pipe::serve_iroh;
use remowt_link_shared::{Address, BifConfig};
use std::result::Result;
use tracing::{debug, warn};

const ONLINE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct IrohTunnel {
	dialer: Arc<TunnelDialer>,
	rpc: WeakRpc<BifConfig>,
	endpoint: Arc<Mutex<Option<Endpoint>>>,
}

impl IrohTunnel {
	pub fn new(dialer: Arc<TunnelDialer>, rpc: &Rpc<BifConfig>) -> Self {
		Self {
			dialer,
			rpc: rpc.clone().downgrade(),
			endpoint: Arc::new(Mutex::new(None)),
		}
	}
}

impl IrohTunnel {
	async fn setup(&self, from: Address, client_id: EndpointId) -> Result<IrohEndpointAddr, Error> {
		let secret = SecretKey::generate();
		let ep = build_endpoint(secret, true)
			.await
			.map_err(|e| Error::Iroh(e.to_string()))?;

		let dialer = self.dialer.clone();
		let rpc = self.rpc.clone();
		let accept_ep = ep.clone();
		tokio::spawn(async move {
			while let Some(incoming) = accept_ep.accept().await {
				let dialer = dialer.clone();
				let rpc = rpc.clone();
				let from = from.clone();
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
									if let Some(rpc) = rpc.upgrade() {
										serve_iroh(&rpc, &dialer, conn, from);
									}
								}
								Err(e) => warn!("iroh accept failed: {e}"),
							}
						});
					}
					Err(e) => warn!("iroh incoming rejected: {e}"),
				}
			}
		});

		let previous = self
			.endpoint
			.lock()
			.expect("not poisoned")
			.replace(ep.clone());
		if let Some(previous) = previous {
			debug!("replacing the previous iroh endpoint");
			tokio::spawn(async move { previous.close().await });
		}

		if tokio::time::timeout(ONLINE_TIMEOUT, ep.online())
			.await
			.is_err()
		{
			debug!("iroh endpoint has no home relay yet, offering direct addresses only");
		}
		Ok(addr_to_wire(&ep.addr()))
	}
}

impl service::Server<BifConfig> for IrohTunnel {
	async fn setup(
		&self,
		from: Address,
		client_id: EndpointId,
	) -> Result<Result<IrohEndpointAddr, Error>, remowt_link_shared::Error> {
		Ok(IrohTunnel::setup(self, from, client_id).await)
	}
}
