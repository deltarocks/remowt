use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bifrostlink::{Resource, Rpc, WeakRpc};
use iroh::endpoint::{Connection, IncomingAddr};
use iroh::{Endpoint, EndpointId, SecretKey};
use remowt_link_shared::generated::remowt::iroh_tunnel::IrohFailed;
use remowt_link_shared::generated::remowt::iroh_tunnel::service;
pub use remowt_link_shared::generated::remowt::iroh_tunnel::service::Client as IrohTunnelClient;
pub use remowt_link_shared::generated::remowt::iroh_tunnel::service::Error;
use remowt_link_shared::iroh_tunnel::{
	DatagramHub, Endpoints, IrohEndpointAddr, OwnedEndpoint, REMOWT_ALPN, TunnelDialer,
	addr_from_wire, addr_to_wire, spawn_path_logger,
};
use remowt_link_shared::pipe::{IrohCarriers, serve_iroh};
use remowt_link_shared::{Address, BifConfig};
use std::result::Result;
use tracing::{debug, warn};

const ONLINE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REPORTED: usize = 256;

#[derive(Default)]
struct Reported(Mutex<HashSet<String>>);

impl Reported {
	fn first(&self, who: String) -> bool {
		let mut reported = self.0.lock().expect("not poisoned");
		reported.len() < MAX_REPORTED && reported.insert(who)
	}

	fn first_from(&self, addr: &IncomingAddr) -> bool {
		self.first(match addr {
			IncomingAddr::Ip(addr) => addr.ip().to_string(),
			other => describe(other),
		})
	}
}

fn describe(addr: &IncomingAddr) -> String {
	match addr {
		IncomingAddr::Ip(addr) => addr.to_string(),
		IncomingAddr::Relay { url, endpoint_id } => format!("{endpoint_id} through {url}"),
		other => format!("{other:?}"),
	}
}

async fn accept_links<P: Send + 'static>(
	ep: Endpoint,
	admit: impl Fn(EndpointId) -> Option<P> + Send + Sync + 'static,
	linked: impl Fn(Connection, P) + Send + Sync + 'static,
) {
	let strays = Reported::default();
	let shared = Arc::new((admit, linked, Reported::default()));
	while let Some(incoming) = ep.accept().await {
		let addr = incoming.remote_addr();
		if incoming.decrypt().is_none() {
			if strays.first_from(&addr) {
				debug!(
					"ignoring packets from {} that start no iroh connection",
					describe(&addr)
				);
			}
			incoming.ignore();
			continue;
		}
		let shared = shared.clone();
		tokio::spawn(async move {
			let (admit, linked, reported) = &*shared;
			let conn = match incoming.await {
				Ok(conn) => conn,
				Err(e) => {
					if reported.first_from(&addr) {
						warn!("iroh handshake with {} failed: {e}", describe(&addr));
					}
					return;
				}
			};
			let id = conn.remote_id();
			let Some(peer) = admit(id) else {
				if reported.first(id.to_string()) {
					warn!(
						"iroh connection from {} rejected: its key {id} is not the expected one",
						describe(&addr)
					);
				}
				conn.close(0u32.into(), b"unexpected peer");
				return;
			};
			linked(conn, peer);
		});
	}
}

struct Peers {
	hub: Arc<DatagramHub>,
	carriers: Arc<IrohCarriers>,
	endpoint: tokio::sync::OnceCell<OwnedEndpoint>,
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
	endpoint: Arc<Mutex<Option<OwnedEndpoint>>>,
	endpoints: Endpoints,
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
			endpoints: Endpoints::default(),
			peers: Arc::new(Peers {
				hub,
				carriers,
				endpoint: tokio::sync::OnceCell::new(),
				allowed: Mutex::new(HashMap::new()),
				dialers: Mutex::new(HashMap::new()),
			}),
		}
	}

	pub async fn close(&self) {
		self.endpoints.close().await;
	}

	async fn peer_endpoint(&self) -> Result<&OwnedEndpoint, Error> {
		self.peers
			.endpoint
			.get_or_try_init(|| async {
				let ep = self
					.endpoints
					.bind(SecretKey::generate(), true)
					.await
					.map_err(|e| {
						Error::IrohFailed(IrohFailed {
							message: e.to_string(),
						})
					})?;
				let peers = Arc::downgrade(&self.peers);
				let admitting = peers.clone();
				let rpc = self.rpc.clone();
				tokio::spawn(accept_links(
					Endpoint::clone(&ep),
					move |id| {
						let peers = admitting.upgrade()?;
						let allowed = peers.allowed.lock().expect("not poisoned");
						allowed.get(&id).cloned()
					},
					move |conn, peer| {
						debug!("iroh peer connection from {peer:?} accepted");
						spawn_path_logger(conn.clone(), "peer");
						if let (Some(peers), Some(rpc)) = (peers.upgrade(), rpc.clone().upgrade()) {
							serve_iroh(&rpc, &peers.dialer(&peer), conn, peer);
						}
					},
				));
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
		let owned = self.endpoints.bind(secret, true).await.map_err(|e| {
			Error::IrohFailed(IrohFailed {
				message: e.to_string(),
			})
		})?;

		let ep = Endpoint::clone(&owned);
		let dialer = self.dialer.clone();
		let rpc = self.rpc.clone();
		tokio::spawn(accept_links(
			ep.clone(),
			move |id| (id == client_id).then(|| from.clone()),
			move |conn, from| {
				debug!("iroh tunnel connection accepted");
				spawn_path_logger(conn.clone(), "agent");
				if let Some(rpc) = rpc.clone().upgrade() {
					serve_iroh(&rpc, &dialer, conn, from);
				}
			},
		));

		let previous = self.endpoint.lock().expect("not poisoned").replace(owned);
		if previous.is_some() {
			debug!("replacing the previous iroh endpoint");
		}
		drop(previous);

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
			if current.as_ref().is_some_and(|ep| ep.id() == id) {
				debug!("the client released its iroh endpoint");
				current.take();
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

#[cfg(test)]
mod tests {
	use std::io::{self, Write};
	use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

	use iroh::endpoint::presets;
	use iroh::{EndpointAddr, RelayMode, TransportAddr};
	use tokio::sync::mpsc;
	use tokio::time::{sleep, timeout};
	use tracing::Level;
	use tracing::subscriber::DefaultGuard;

	use super::*;

	const STEP: Duration = Duration::from_secs(10);

	#[derive(Clone, Default)]
	struct Log(Arc<Mutex<Vec<u8>>>);

	impl Write for Log {
		fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
			self.0.lock().expect("lock").extend_from_slice(bytes);
			Ok(bytes.len())
		}

		fn flush(&mut self) -> io::Result<()> {
			Ok(())
		}
	}

	impl Log {
		fn start() -> (Self, DefaultGuard) {
			let log = Self::default();
			let writer = log.clone();
			let subscriber = tracing_subscriber::fmt()
				.with_ansi(false)
				.without_time()
				.with_max_level(Level::DEBUG)
				.with_writer(move || writer.clone())
				.finish();
			(log, tracing::subscriber::set_default(subscriber))
		}

		fn text(&self) -> String {
			String::from_utf8(self.0.lock().expect("lock").clone()).expect("utf8")
		}

		fn own(&self) -> Vec<String> {
			self.text()
				.lines()
				.filter(|line| line.contains(" remowt_endpoints::"))
				.map(|line| line.trim_start().to_owned())
				.collect()
		}
	}

	async fn endpoint(secret: SecretKey, alpn: &[u8]) -> Endpoint {
		Endpoint::builder(presets::N0)
			.secret_key(secret)
			.relay_mode(RelayMode::Disabled)
			.alpns(vec![alpn.to_vec()])
			.bind()
			.await
			.expect("bind")
	}

	fn loopback(ep: &Endpoint) -> SocketAddr {
		let port = ep
			.bound_sockets()
			.into_iter()
			.find(SocketAddr::is_ipv4)
			.expect("an ipv4 socket")
			.port();
		(Ipv4Addr::LOCALHOST, port).into()
	}

	struct Agent {
		ep: Endpoint,
		linked: mpsc::UnboundedReceiver<(Connection, &'static str)>,
	}

	impl Agent {
		async fn allowing(id: EndpointId) -> Self {
			let ep = endpoint(SecretKey::generate(), REMOWT_ALPN).await;
			let (tx, linked) = mpsc::unbounded_channel();
			tokio::spawn(accept_links(
				ep.clone(),
				move |peer| (peer == id).then_some("client"),
				move |conn, peer| tx.send((conn, peer)).expect("test runs"),
			));
			Self { ep, linked }
		}

		fn addr(&self) -> EndpointAddr {
			EndpointAddr::from_parts(self.ep.id(), [TransportAddr::Ip(loopback(&self.ep))])
		}

		async fn takes(&mut self, client: &Endpoint) {
			let conn = client
				.connect(self.addr(), REMOWT_ALPN)
				.await
				.expect("connect");
			let (accepted, peer) = timeout(STEP, self.linked.recv())
				.await
				.expect("in time")
				.expect("linked");
			assert_eq!(accepted.remote_id(), client.id());
			assert_eq!(peer, "client");
			assert!(conn.close_reason().is_none());
		}
	}

	fn stray_initial(n: u8) -> Vec<u8> {
		let mut packet = vec![0xc3, 0, 0, 0, 1, 8];
		packet.extend([n; 8]);
		packet.push(8);
		packet.extend([!n; 8]);
		packet.push(0);
		packet.extend((0x4000u16 | 1174).to_be_bytes());
		packet.resize(1200, n);
		packet
	}

	#[tokio::test]
	async fn an_agent_that_ends_closes_all_its_endpoints() {
		let (log, _guard) = Log::start();
		let rpc = Rpc::<BifConfig>::new(Address::User);
		let hub = DatagramHub::new(&rpc);
		let dialer = Arc::new(TunnelDialer::new(hub.router(Address::User)));
		let tunnel = IrohTunnel::new(dialer, hub, Arc::default(), &rpc);
		let id = SecretKey::generate().public();
		let first = tunnel.setup(Address::User, id).await.expect("set up");
		let second = tunnel.setup(Address::User, id).await.expect("set up");
		tunnel.peer_addr().await.expect("a peer endpoint");
		tunnel.close().await;
		drop((first, second, tunnel, rpc));
		sleep(Duration::from_millis(200)).await;
		assert!(
			!log.text().contains("Endpoint dropped without"),
			"{}",
			log.text()
		);
	}

	#[tokio::test]
	async fn the_expected_peer_connects() {
		let (log, _guard) = Log::start();
		let client = endpoint(SecretKey::generate(), REMOWT_ALPN).await;
		Agent::allowing(client.id()).await.takes(&client).await;
		assert_eq!(log.own(), Vec::<String>::new());
	}

	#[tokio::test]
	async fn a_wrong_key_is_rejected_and_named_once() {
		let (log, _guard) = Log::start();
		let client = endpoint(SecretKey::generate(), REMOWT_ALPN).await;
		let stranger = endpoint(SecretKey::generate(), REMOWT_ALPN).await;
		let mut agent = Agent::allowing(client.id()).await;
		for _ in 0..3 {
			let conn = stranger
				.connect(agent.addr(), REMOWT_ALPN)
				.await
				.expect("handshake");
			let reason = timeout(STEP, conn.closed()).await.expect("closed");
			assert!(reason.to_string().contains("unexpected peer"), "{reason}");
		}
		let own = log.own();
		assert_eq!(own.len(), 1, "{own:?}");
		assert!(
			own[0]
				.starts_with("WARN remowt_endpoints::iroh_tunnel: iroh connection from 127.0.0.1:"),
			"{own:?}"
		);
		assert!(
			own[0].ends_with(&format!(
				"rejected: its key {} is not the expected one",
				stranger.id()
			)),
			"{own:?}"
		);
		agent.takes(&client).await;
	}

	#[tokio::test]
	async fn another_protocol_is_a_failed_handshake() {
		let (log, _guard) = Log::start();
		let client = endpoint(SecretKey::generate(), REMOWT_ALPN).await;
		let agent = Agent::allowing(client.id()).await;
		for _ in 0..2 {
			assert!(client.connect(agent.addr(), b"other/0").await.is_err());
		}
		sleep(Duration::from_millis(200)).await;
		let own = log.own();
		assert_eq!(own.len(), 1, "{own:?}");
		assert!(
			own[0]
				.starts_with("WARN remowt_endpoints::iroh_tunnel: iroh handshake with 127.0.0.1:"),
			"{own:?}"
		);
	}

	#[tokio::test]
	async fn stray_packets_are_no_warning_and_named_once() {
		let (log, _guard) = Log::start();
		let client = endpoint(SecretKey::generate(), REMOWT_ALPN).await;
		let mut agent = Agent::allowing(client.id()).await;
		let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
		for n in 0..64 {
			relay
				.send_to(&stray_initial(n), loopback(&agent.ep))
				.expect("send");
		}
		timeout(STEP, async {
			while log.own().is_empty() {
				sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("logged");
		agent.takes(&client).await;
		let stray = format!(
			"DEBUG remowt_endpoints::iroh_tunnel: ignoring packets from {} that start no iroh connection",
			relay.local_addr().expect("addr")
		);
		assert_eq!(log.own(), [stray]);
		assert!(client.connect(agent.addr(), b"other/0").await.is_err());
		sleep(Duration::from_millis(200)).await;
		let own = log.own();
		assert_eq!(own.len(), 2, "{own:?}");
		assert!(own[1].starts_with("WARN"), "{own:?}");
	}
}
