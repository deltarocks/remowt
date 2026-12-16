use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bifrostlink::{Resource, Rpc, WeakRpc};
use iroh::{Endpoint, EndpointId, SecretKey};
use remowt_link_shared::generated::remowt::iroh_tunnel::IrohFailed;
use remowt_link_shared::generated::remowt::iroh_tunnel::service;
pub use remowt_link_shared::generated::remowt::iroh_tunnel::service::Client as IrohTunnelClient;
pub use remowt_link_shared::generated::remowt::iroh_tunnel::service::Error;
use remowt_link_shared::iroh_tunnel::{
	DatagramHub, IrohEndpointAddr, REMOWT_ALPN, TunnelDialer, addr_from_wire, addr_to_wire,
	build_endpoint, spawn_path_logger,
};
use remowt_link_shared::pipe::{IrohCarriers, serve_iroh};
use remowt_link_shared::{Address, BifConfig};
use std::result::Result;
use tracing::{debug, warn};

const ONLINE_TIMEOUT: Duration = Duration::from_secs(5);

struct Peers {
	hub: Arc<DatagramHub>,
	carriers: Arc<IrohCarriers>,
	endpoint: tokio::sync::OnceCell<Endpoint>,
	allowed: Mutex<HashMap<EndpointId, Address>>,
	dialers: Mutex<HashMap<Address, Arc<TunnelDialer>>>,
}

impl Peers {
	fn dialer(&self, peer: &Address) -> Arc<TunnelDialer> {
		let mut dialers = self.dialers.lock().expect("not poisoned");
		if let Some(dialer) = dialers.get(peer) {
			return dialer.clone();
		}
		let dialer = Arc::new(TunnelDialer::new(self.hub.router(peer.clone())));
		self.carriers.add(peer.clone(), &dialer);
		dialers.insert(peer.clone(), dialer.clone());
		dialer
	}
}

#[derive(Clone)]
pub struct IrohTunnel {
	dialer: Arc<TunnelDialer>,
	rpc: WeakRpc<BifConfig>,
	endpoint: Arc<Mutex<Option<Endpoint>>>,
	peers: Arc<Peers>,
}

impl IrohTunnel {
	pub fn new(
		dialer: Arc<TunnelDialer>,
		hub: Arc<DatagramHub>,
		carriers: Arc<IrohCarriers>,
		rpc: &Rpc<BifConfig>,
	) -> Self {
		Self {
			dialer,
			rpc: rpc.clone().downgrade(),
			endpoint: Arc::new(Mutex::new(None)),
			peers: Arc::new(Peers {
				hub,
				carriers,
				endpoint: tokio::sync::OnceCell::new(),
				allowed: Mutex::new(HashMap::new()),
				dialers: Mutex::new(HashMap::new()),
			}),
		}
	}

	async fn peer_endpoint(&self) -> Result<&Endpoint, Error> {
		self.peers
			.endpoint
			.get_or_try_init(|| async {
				let ep = build_endpoint(SecretKey::generate(), true)
					.await
					.map_err(|e| {
						Error::IrohFailed(IrohFailed {
							message: e.to_string(),
						})
					})?;
				let accept_ep = ep.clone();
				let peers = Arc::downgrade(&self.peers);
				let rpc = self.rpc.clone();
				tokio::spawn(async move {
					while let Some(incoming) = accept_ep.accept().await {
						let (Some(peers), rpc) = (peers.upgrade(), rpc.clone()) else {
							break;
						};
						let accepting = match incoming.accept() {
							Ok(accepting) => accepting,
							Err(e) => {
								warn!("iroh peer incoming rejected: {e}");
								continue;
							}
						};
						tokio::spawn(async move {
							let conn = match accepting.await {
								Ok(conn) => conn,
								Err(e) => {
									warn!("iroh peer accept failed: {e}");
									return;
								}
							};
							let peer = peers
								.allowed
								.lock()
								.expect("not poisoned")
								.get(&conn.remote_id())
								.cloned();
							let Some(peer) = peer else {
								warn!(
									"iroh: rejecting a peer connection from an unexpected endpoint"
								);
								conn.close(0u32.into(), b"unexpected peer");
								return;
							};
							debug!("iroh peer connection from {peer:?} accepted");
							spawn_path_logger(conn.clone(), "peer");
							if let Some(rpc) = rpc.upgrade() {
								serve_iroh(&rpc, &peers.dialer(&peer), conn, peer);
							}
						});
					}
				});
				if tokio::time::timeout(ONLINE_TIMEOUT, ep.online())
					.await
					.is_err()
				{
					debug!(
						"iroh peer endpoint has no home relay yet, offering direct addresses only"
					);
				}
				Ok(ep)
			})
			.await
	}

	async fn peer_addr(&self) -> Result<IrohEndpointAddr, Error> {
		Ok(addr_to_wire(&self.peer_endpoint().await?.addr()))
	}

	async fn peer_allow(&self, peer: Address, id: EndpointId) -> Result<Resource<()>, Error> {
		self.peer_endpoint().await?;
		let mut allowed = self.peers.allowed.lock().expect("not poisoned");
		allowed.retain(|_, known| *known != peer);
		allowed.insert(id, peer.clone());
		let peers = Arc::downgrade(&self.peers);
		Ok(Resource::new((), move || {
			if let Some(peers) = peers.upgrade() {
				let mut allowed = peers.allowed.lock().expect("not poisoned");
				if allowed.get(&id) == Some(&peer) {
					allowed.remove(&id);
				}
			}
		}))
	}

	async fn peer_dial(
		&self,
		peer: Address,
		addr: IrohEndpointAddr,
	) -> Result<Resource<()>, Error> {
		let ep = self.peer_endpoint().await?;
		let expected = addr.id;
		let addr = addr_from_wire(&addr).map_err(|e| {
			Error::IrohFailed(IrohFailed {
				message: e.to_string(),
			})
		})?;
		let conn = ep.connect(addr, REMOWT_ALPN).await.map_err(|e| {
			Error::IrohFailed(IrohFailed {
				message: e.to_string(),
			})
		})?;
		if conn.remote_id() != expected {
			conn.close(0u32.into(), b"unexpected peer");
			return Err(Error::IrohFailed(IrohFailed {
				message: "iroh peer identity mismatch".to_owned(),
			}));
		}
		debug!("iroh peer connection to {peer:?} established");
		spawn_path_logger(conn.clone(), "peer");
		let rpc = self.rpc.clone().upgrade().ok_or_else(|| {
			Error::IrohFailed(IrohFailed {
				message: "the agent is stopping".to_owned(),
			})
		})?;
		let dialed = conn.clone();
		serve_iroh(&rpc, &self.peers.dialer(&peer), conn, peer);
		Ok(Resource::new((), move || {
			dialed.close(0u32.into(), b"released");
		}))
	}

	fn peer_report(&self, peer: &Address) -> Result<String, Error> {
		let dialer = self
			.peers
			.dialers
			.lock()
			.expect("not poisoned")
			.get(peer)
			.cloned()
			.ok_or_else(|| {
				Error::IrohFailed(IrohFailed {
					message: format!("no iroh link to {peer:?}"),
				})
			})?;
		let state = match dialer.live_conn() {
			Some(_) if dialer.router().is_direct() => "direct",
			Some(_) => "relayed",
			None => "down",
		};
		Ok(format!("{state}, {}", dialer.report()))
	}
}

fn close_later(ep: Endpoint) {
	if let Ok(runtime) = tokio::runtime::Handle::try_current() {
		runtime.spawn(async move { ep.close().await });
	}
}

fn user_only(from: &Address) -> Result<(), Error> {
	if *from == Address::User {
		Ok(())
	} else {
		Err(Error::IrohFailed(IrohFailed {
			message: format!("{from:?} may not manage iroh peers"),
		}))
	}
}

impl IrohTunnel {
	async fn setup(
		&self,
		from: Address,
		client_id: EndpointId,
	) -> Result<Resource<IrohEndpointAddr>, Error> {
		let secret = SecretKey::generate();
		let ep = build_endpoint(secret, true).await.map_err(|e| {
			Error::IrohFailed(IrohFailed {
				message: e.to_string(),
			})
		})?;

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
			close_later(previous);
		}

		if tokio::time::timeout(ONLINE_TIMEOUT, ep.online())
			.await
			.is_err()
		{
			debug!("iroh endpoint has no home relay yet, offering direct addresses only");
		}
		let current = self.endpoint.clone();
		let id = ep.id();
		Ok(Resource::new(addr_to_wire(&ep.addr()), move || {
			let mut current = current.lock().expect("not poisoned");
			if current.as_ref().is_some_and(|ep| ep.id() == id)
				&& let Some(ep) = current.take()
			{
				debug!("the client released its iroh endpoint");
				close_later(ep);
			}
		}))
	}
}

impl service::Server<BifConfig> for IrohTunnel {
	async fn setup(
		&self,
		from: Address,
		client_id: EndpointId,
	) -> Result<Resource<IrohEndpointAddr>, Error> {
		IrohTunnel::setup(self, from, client_id).await
	}
	async fn peer_addr(&self, from: Address) -> Result<IrohEndpointAddr, Error> {
		user_only(&from)?;
		IrohTunnel::peer_addr(self).await
	}
	async fn peer_allow(
		&self,
		from: Address,
		peer: Address,
		id: EndpointId,
	) -> Result<Resource<()>, Error> {
		user_only(&from)?;
		IrohTunnel::peer_allow(self, peer, id).await
	}
	async fn peer_dial(
		&self,
		from: Address,
		peer: Address,
		addr: IrohEndpointAddr,
	) -> Result<Resource<()>, Error> {
		user_only(&from)?;
		IrohTunnel::peer_dial(self, peer, addr).await
	}
	async fn peer_report(&self, from: Address, peer: Address) -> Result<String, Error> {
		user_only(&from)?;
		IrohTunnel::peer_report(self, &peer)
	}
}
