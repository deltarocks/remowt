use std::collections::HashMap;
use std::io;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Result;
use bifrostlink::{Rpc, WeakRpc};
use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use iroh::endpoint::transports::{AddrKind, PathSelection, PathSelectionContext, PathSelector};
use iroh::endpoint::{Connection, PathEvent, QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

pub use crate::generated::remowt::iroh_tunnel::IrohEndpointAddr;
use crate::stream_ledger::{Held, Ledger};
use crate::{Address, BifConfig};

pub const REMOWT_ALPN: &[u8] = b"remowt/tunnel/0";

pub const DATAGRAM_CHANNEL: u64 = 1;

const RTT_SWITCHING_MIN: Duration = Duration::from_millis(5);

const PATH_KEEP_ALIVE: Duration = Duration::from_secs(2);
const PATH_MAX_IDLE: Duration = Duration::from_secs(15);

/// How many bidirectional streams a peer may have open on one connection. Each nix daemon connection
/// is one, and a run copying closures between machines wants dozens per host at once.
pub(crate) const MAX_STREAMS: u32 = 1024;

/// How long to wait for stream credit before calling the link full. Opening is meant to be immediate,
/// so anything approaching this is the peer's limit rather than a slow network.
const OPEN_STREAM_TIMEOUT: Duration = Duration::from_secs(30);

fn rtt_switch_threshold(current: Duration) -> Duration {
	RTT_SWITCHING_MIN.max(current / 7)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PathTier {
	Direct,
	Relay,
}

fn path_tier(kind: &AddrKind) -> PathTier {
	match kind {
		AddrKind::IpV4 | AddrKind::IpV6 => PathTier::Direct,
		_ => PathTier::Relay,
	}
}

#[derive(Debug)]
struct FastestPathSelector;

impl PathSelector for FastestPathSelector {
	fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
		let current = ctx.current();
		let mut best = None;
		let mut current_key: Option<(PathTier, Duration)> = None;
		for psd in ctx.paths() {
			let network_path = psd.network_path();
			let Some(stats) = psd.stats() else {
				continue;
			};
			if stats.udp_rx.datagrams == 0 {
				continue;
			}
			let key = (path_tier(&network_path.addr_kind()), stats.rtt);
			if Some(network_path) == current && current_key.is_none_or(|c| key < c) {
				current_key = Some(key);
			}
			if best.as_ref().is_none_or(|&(_, best_key)| key < best_key) {
				best = Some((psd, key));
			}
		}

		let mut selection = PathSelection::none();
		let Some((best_psd, (best_tier, best_rtt))) = best else {
			return selection;
		};
		let Some((current_tier, current_rtt)) = current_key else {
			info!(
				path = %best_psd.network_path(),
				tier = ?best_tier,
				rtt = ?best_rtt,
				"iroh path selected"
			);
			selection.set(&best_psd);
			return selection;
		};
		if best_tier < current_tier || best_rtt + rtt_switch_threshold(current_rtt) <= current_rtt {
			info!(
				path = %best_psd.network_path(),
				tier = ?best_tier,
				rtt = ?best_rtt,
				previous_tier = ?current_tier,
				previous_rtt = ?current_rtt,
				"iroh path switched"
			);
			selection.set(&best_psd)
		}
		selection
	}
}

const PATH_LOG_INTERVAL: Duration = Duration::from_secs(10);

pub fn spawn_path_logger(conn: Connection, side: &'static str) {
	let events_conn = conn.clone();
	tokio::spawn(async move {
		let mut events = events_conn.path_events();
		while let Some(event) = events.next().await {
			match event {
				PathEvent::Opened { id, .. } => debug!(side, ?id, "iroh path opened"),
				PathEvent::Selected { id, .. } => {
					debug!(side, ?id, "iroh path selected by transport")
				}
				PathEvent::Closed { id, last_stats, .. } => info!(
					side,
					?id,
					rtt = ?last_stats.rtt,
					tx_datagrams = last_stats.udp_tx.datagrams,
					rx_datagrams = last_stats.udp_rx.datagrams,
					tx_bytes = last_stats.udp_tx.bytes,
					rx_bytes = last_stats.udp_rx.bytes,
					lost_packets = last_stats.lost_packets,
					lost_bytes = last_stats.lost_bytes,
					congestion_events = last_stats.congestion_events,
					current_mtu = last_stats.current_mtu,
					sent_plpmtud_probes = last_stats.sent_plpmtud_probes,
					lost_plpmtud_probes = last_stats.lost_plpmtud_probes,
					black_holes_detected = last_stats.black_holes_detected,
					"iroh path closed"
				),
				PathEvent::Lagged { missed, .. } => {
					warn!(side, missed, "iroh path event stream lagged")
				}
				_ => {}
			}
		}
		debug!(side, "iroh path event stream ended");
	});
	tokio::spawn(async move {
		let mut previous = None;
		loop {
			let (report, selected) = {
				let paths = conn.paths();
				let mut entries: Vec<_> = paths
					.iter()
					.map(|p| (p.remote_addr().to_string(), p.rtt(), p.is_selected()))
					.collect();
				if entries.is_empty() {
					break;
				}
				entries.sort_by_key(|(_, rtt, _)| *rtt);
				let selected = entries
					.iter()
					.find(|(_, _, sel)| *sel)
					.map(|(addr, rtt, _)| (addr.clone(), *rtt));
				let report = entries
					.iter()
					.map(|(addr, rtt, sel)| {
						format!("{}{addr} rtt={rtt:?}", if *sel { "*" } else { "" })
					})
					.collect::<Vec<_>>()
					.join(" ");
				(report, selected)
			};

			match (&previous, &selected) {
				(Some(before), Some((now, _))) if before != now => {
					info!(side, %report, "iroh path selection changed")
				}
				_ => debug!(side, %report, "iroh paths"),
			}

			if let Some((sel_addr, sel_rtt)) = &selected {
				let paths = conn.paths();
				let best_other = paths
					.iter()
					.filter(|p| !p.is_selected())
					.map(|p| (p.remote_addr().to_string(), p.rtt()))
					.min_by_key(|(_, rtt)| *rtt);
				if let Some((other_addr, other_rtt)) = best_other {
					let threshold = rtt_switch_threshold(*sel_rtt);
					debug!(
						side,
						selected = %sel_addr,
						selected_rtt = ?sel_rtt,
						candidate = %other_addr,
						candidate_rtt = ?other_rtt,
						required_margin = ?threshold,
						actual_margin = ?sel_rtt.checked_sub(other_rtt),
						switches = other_rtt + threshold <= *sel_rtt,
						"iroh path switch margin"
					);
				}
			}
			previous = selected.map(|(addr, _)| addr);

			tokio::select! {
				_ = tokio::time::sleep(PATH_LOG_INTERVAL) => {}
				_ = conn.closed() => break,
			}
		}
		debug!(side, "iroh path logger ended");
	});
}

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Endpoints(Arc<EndpointsInner>);

struct EndpointsInner {
	live: Mutex<HashMap<EndpointId, Endpoint>>,
	closing: watch::Sender<usize>,
}

impl Default for Endpoints {
	fn default() -> Self {
		Self(Arc::new(EndpointsInner {
			live: Mutex::default(),
			closing: watch::Sender::new(0),
		}))
	}
}

struct Closing(Arc<EndpointsInner>);

impl Drop for Closing {
	fn drop(&mut self) {
		self.0.closing.send_modify(|closing| *closing -= 1);
	}
}

impl Endpoints {
	pub async fn bind(&self, secret: SecretKey, accept: bool) -> Result<OwnedEndpoint> {
		let endpoint = build_endpoint(secret, accept).await?;
		let mut live = self.0.live.lock().expect("lock");
		live.insert(endpoint.id(), endpoint.clone());
		Ok(OwnedEndpoint {
			endpoint,
			owner: self.clone(),
			runtime: Handle::current(),
		})
	}

	fn close_later(&self, endpoint: Endpoint, runtime: &Handle) {
		self.0.closing.send_modify(|closing| *closing += 1);
		let closing = Closing(self.0.clone());
		runtime.spawn(async move {
			endpoint.close().await;
			drop(closing);
		});
	}

	pub async fn close(&self) {
		let live = std::mem::take(&mut *self.0.live.lock().expect("lock"));
		for endpoint in live.into_values() {
			self.close_later(endpoint, &Handle::current());
		}
		let mut closing = self.0.closing.subscribe();
		let closed = closing.wait_for(|closing| *closing == 0);
		if tokio::time::timeout(CLOSE_TIMEOUT, closed).await.is_err() {
			debug!("iroh endpoints didn't close within {CLOSE_TIMEOUT:?}");
		}
	}
}

pub struct OwnedEndpoint {
	endpoint: Endpoint,
	owner: Endpoints,
	runtime: Handle,
}

impl Deref for OwnedEndpoint {
	type Target = Endpoint;

	fn deref(&self) -> &Endpoint {
		&self.endpoint
	}
}

impl Drop for OwnedEndpoint {
	fn drop(&mut self) {
		let mut live = self.owner.0.live.lock().expect("lock");
		let endpoint = live.remove(&self.endpoint.id());
		drop(live);
		if let Some(endpoint) = endpoint {
			self.owner.close_later(endpoint, &self.runtime);
		}
	}
}

pub async fn build_endpoint(secret: SecretKey, accept: bool) -> Result<Endpoint> {
	let mut builder = Endpoint::builder(presets::N0)
		.secret_key(secret)
		.path_selector(Arc::new(FastestPathSelector))
		.transport_config(
			QuicTransportConfig::builder()
				.default_path_keep_alive_interval(PATH_KEEP_ALIVE)
				.default_path_max_idle_timeout(PATH_MAX_IDLE)
				// Every nix daemon connection to a host is one bidirectional stream on this single link,
				// and the default allows a hundred. A build that copies closures between machines opens
				// far more than that - a copy alone wants one per worker on each side - so the limit is
				// reached in normal use, where it presents as an open that never returns.
				.max_concurrent_bidi_streams(MAX_STREAMS.into())
				.build(),
		);
	if accept {
		builder = builder.alpns(vec![REMOWT_ALPN.to_vec()]);
	}
	Ok(builder.bind().await?)
}

pub struct IrohBiStream {
	send: SendStream,
	recv: RecvStream,
	held: Held,
}

impl IrohBiStream {
	pub fn new(send: SendStream, recv: RecvStream, held: Held) -> Self {
		Self { send, recv, held }
	}
}

impl AsyncRead for IrohBiStream {
	fn poll_read(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		let wanted = buf.remaining() != 0;
		let before = buf.filled().len();
		let poll = AsyncRead::poll_read(Pin::new(&mut this.recv), cx, buf);
		match &poll {
			Poll::Ready(Ok(())) => {
				let read = buf.filled().len() - before;
				if read != 0 {
					this.held.received(read);
				} else if wanted {
					this.held.peer_closed();
				}
			}
			Poll::Ready(Err(_)) => this.held.peer_closed(),
			Poll::Pending => {}
		}
		poll
	}
}

impl AsyncWrite for IrohBiStream {
	fn poll_write(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<io::Result<usize>> {
		let this = self.get_mut();
		let poll = AsyncWrite::poll_write(Pin::new(&mut this.send), cx, buf);
		match &poll {
			Poll::Ready(Ok(written)) => this.held.sent(*written),
			Poll::Ready(Err(_)) => this.held.peer_closed(),
			Poll::Pending => {}
		}
		poll
	}
	fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().send), cx)
	}
	fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		let poll = AsyncWrite::poll_shutdown(Pin::new(&mut this.send), cx);
		if poll.is_ready() {
			this.held.closed();
		}
		poll
	}
}

pub fn addr_to_wire(addr: &EndpointAddr) -> IrohEndpointAddr {
	let mut relay = None;
	let mut direct = Vec::new();
	for transport in &addr.addrs {
		match transport {
			TransportAddr::Ip(socket) => direct.push(socket.to_string()),
			TransportAddr::Relay(url) => relay = Some(url.to_string()),
			_ => {}
		}
	}
	IrohEndpointAddr {
		id: addr.id,
		relay,
		direct,
	}
}

pub fn addr_from_wire(addr: &IrohEndpointAddr) -> Result<EndpointAddr> {
	let mut transports = Vec::new();
	for socket in &addr.direct {
		transports.push(TransportAddr::Ip(socket.parse()?));
	}
	if let Some(relay) = &addr.relay {
		transports.push(TransportAddr::Relay(relay.parse()?));
	}
	Ok(EndpointAddr::from_parts(addr.id, transports))
}

#[derive(Clone)]
pub struct TunnelDialer {
	conn: watch::Sender<Option<Connection>>,
	generation: Arc<AtomicU64>,
	router: Arc<DatagramRouter>,
	ledger: Ledger,
}

impl TunnelDialer {
	pub fn new(router: Arc<DatagramRouter>) -> Self {
		let (conn, _) = watch::channel(None);
		Self {
			conn,
			generation: Arc::new(AtomicU64::new(0)),
			router,
			ledger: Ledger::default(),
		}
	}

	pub fn set_conn(&self, conn: Connection) -> u64 {
		let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
		self.router.set_conn(conn.clone());
		self.conn.send_replace(Some(conn));
		generation
	}

	pub fn is_current(&self, generation: u64) -> bool {
		self.generation.load(Ordering::Relaxed) == generation
	}

	pub fn clear(&self) {
		self.conn.send_replace(None);
		self.router.clear();
	}

	pub fn router(&self) -> Arc<DatagramRouter> {
		self.router.clone()
	}

	pub fn live_conn(&self) -> Option<Connection> {
		self.conn
			.borrow()
			.clone()
			.filter(|c| c.close_reason().is_none())
	}

	pub fn has_live_conn(&self) -> bool {
		self.live_conn().is_some()
	}

	pub fn report(&self) -> String {
		self.ledger.report()
	}

	pub fn accepted(&self, send: SendStream, recv: RecvStream, purpose: &str) -> IrohBiStream {
		IrohBiStream::new(send, recv, self.ledger.hold(purpose))
	}

	pub async fn open(&self, purpose: &str) -> io::Result<IrohBiStream> {
		debug!(purpose, "tunnel over iroh");
		let conn = self
			.live_conn()
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no iroh connection"))?;
		// `open_bi` is documented as instantaneous "unless blocked by flow control", and that
		// exception is the whole problem: past the peer's concurrent stream limit it simply waits
		// for credit, with nothing to say why and no bound on how long. A caller cannot tell that
		// apart from a slow host, so it waits forever on what is really a full link.
		let waiting = self.ledger.wait(purpose);
		let (send, recv) = tokio::time::timeout(OPEN_STREAM_TIMEOUT, conn.open_bi())
			.await
			.map_err(|_| {
				io::Error::other(format!(
					"no stream to the peer within {OPEN_STREAM_TIMEOUT:?}; its concurrent \
					 stream limit is reached and nothing is releasing one [this side: {}]",
					self.ledger.report()
				))
			})?
			.map_err(io::Error::other)?;
		drop(waiting);
		Ok(IrohBiStream::new(send, recv, self.ledger.hold(purpose)))
	}
}

fn selected_direct(conn: &Connection) -> bool {
	conn.paths()
		.iter()
		.any(|p| p.is_selected() && matches!(p.remote_addr(), iroh::TransportAddr::Ip(_)))
}

pub fn watch_direct(conn: Connection, on_change: impl Fn(bool) + Send + 'static) {
	tokio::spawn(async move {
		let mut events = conn.path_events();
		let mut direct = selected_direct(&conn);
		on_change(direct);
		loop {
			tokio::select! {
				event = events.next() => {
					if event.is_none() {
						break;
					}
				}
				_ = conn.closed() => break,
			}
			let now = selected_direct(&conn);
			if now != direct {
				direct = now;
				debug!(direct, "iroh direct path changed");
				on_change(direct);
			}
		}
		if direct {
			on_change(false);
		}
	});
}

const DGRAM_HEADER: usize = 16;

type DatagramRoutes = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<(u64, Bytes)>>>>;

pub struct DatagramRouter {
	rpc: WeakRpc<BifConfig>,
	peer: Address,
	conn: Mutex<Option<Connection>>,
	direct: AtomicBool,
	routes: DatagramRoutes,
}

pub struct DatagramHub {
	rpc: WeakRpc<BifConfig>,
	routers: Mutex<HashMap<Address, Weak<DatagramRouter>>>,
}

impl DatagramHub {
	pub fn new(rpc: &Rpc<BifConfig>) -> Arc<Self> {
		let hub = Arc::new(Self {
			rpc: rpc.clone().downgrade(),
			routers: Mutex::new(HashMap::new()),
		});
		let weak = Arc::downgrade(&hub);
		rpc.on_datagram(DATAGRAM_CHANNEL, move |from, datagram| {
			let Some(hub) = weak.upgrade() else {
				return;
			};
			let router = hub
				.routers
				.lock()
				.expect("lock")
				.get(&from)
				.and_then(Weak::upgrade);
			match router {
				Some(router) => router.deliver(datagram),
				None => debug!("dropping a datagram from {from:?}, which has no router"),
			}
		});
		hub
	}

	pub fn router(&self, peer: Address) -> Arc<DatagramRouter> {
		let router = DatagramRouter::detached(self.rpc.clone(), peer.clone());
		let mut routers = self.routers.lock().expect("lock");
		routers.retain(|_, router| router.strong_count() != 0);
		routers.insert(peer, Arc::downgrade(&router));
		router
	}
}

impl DatagramRouter {
	fn detached(rpc: WeakRpc<BifConfig>, peer: Address) -> Arc<Self> {
		Arc::new(Self {
			rpc,
			peer,
			conn: Mutex::new(None),
			direct: AtomicBool::new(false),
			routes: Arc::new(Mutex::new(HashMap::new())),
		})
	}

	pub fn new(rpc: &Rpc<BifConfig>, peer: Address) -> Arc<Self> {
		let router = Self::detached(rpc.clone().downgrade(), peer);
		let weak = Arc::downgrade(&router);
		rpc.on_datagram(DATAGRAM_CHANNEL, move |from, datagram| {
			let Some(router) = weak.upgrade() else {
				return;
			};
			if from == router.peer {
				router.deliver(datagram);
			} else {
				debug!(
					"dropping a datagram from {from:?}, which is not {:?}",
					router.peer
				);
			}
		});
		router
	}

	fn set_conn(self: &Arc<Self>, conn: Connection) {
		*self.conn.lock().expect("lock") = Some(conn.clone());
		let router = Arc::downgrade(self);
		tokio::spawn(async move {
			loop {
				match conn.read_datagram().await {
					Ok(datagram) => {
						let Some(router) = router.upgrade() else {
							break;
						};
						router.deliver(datagram);
					}
					Err(e) => {
						debug!("datagram read loop ended: {e}");
						break;
					}
				}
			}
		});
	}

	fn clear(&self) {
		self.conn.lock().expect("lock").take();
		self.direct.store(false, Ordering::Relaxed);
	}

	pub fn set_direct(&self, direct: bool) {
		self.direct.store(direct, Ordering::Relaxed);
	}

	pub fn is_direct(&self) -> bool {
		self.direct.load(Ordering::Relaxed)
	}

	fn deliver(&self, datagram: Bytes) {
		if datagram.len() < DGRAM_HEADER {
			return;
		}
		let session = u64::from_be_bytes(datagram[0..8].try_into().expect("8 bytes"));
		let sub = u64::from_be_bytes(datagram[8..16].try_into().expect("8 bytes"));
		let payload = datagram.slice(DGRAM_HEADER..);
		let tx = self.routes.lock().expect("lock").get(&session).cloned();
		if let Some(tx) = tx {
			let _ = tx.send((sub, payload));
		}
	}

	pub fn register(&self, session: u64) -> mpsc::UnboundedReceiver<(u64, Bytes)> {
		let (tx, rx) = mpsc::unbounded_channel();
		self.routes.lock().expect("lock").insert(session, tx);
		rx
	}

	pub fn unregister(&self, session: u64) {
		self.routes.lock().expect("lock").remove(&session);
	}

	pub fn send(&self, session: u64, sub: u64, payload: &[u8]) -> io::Result<()> {
		let mut buf = BytesMut::with_capacity(DGRAM_HEADER + payload.len());
		buf.extend_from_slice(&session.to_be_bytes());
		buf.extend_from_slice(&sub.to_be_bytes());
		buf.extend_from_slice(payload);
		let conn = self
			.direct
			.load(Ordering::Relaxed)
			.then(|| self.conn.lock().expect("lock").clone())
			.flatten()
			.filter(|c| c.close_reason().is_none());
		if let Some(conn) = conn {
			return conn.send_datagram(buf.freeze()).map_err(io::Error::other);
		}
		let rpc = self
			.rpc
			.clone()
			.upgrade()
			.ok_or_else(|| io::Error::other("rpc stopped"))?;
		rpc.remote(self.peer.clone())
			.datagram(DATAGRAM_CHANNEL, &buf);
		Ok(())
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;
	use iroh::RelayMode;

	pub(crate) async fn endpoint(secret: SecretKey, accept: bool) -> Endpoint {
		let mut builder = Endpoint::builder(presets::N0)
			.secret_key(secret)
			.relay_mode(RelayMode::Disabled);
		if accept {
			builder = builder.alpns(vec![REMOWT_ALPN.to_vec()]);
		}
		builder.bind().await.expect("bind")
	}

	pub(crate) fn loopback_addr(ep: &Endpoint) -> EndpointAddr {
		let addrs = ep.bound_sockets().into_iter().map(|mut addr| {
			if addr.ip().is_unspecified() {
				addr.set_ip(match addr {
					std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
					std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
				});
			}
			TransportAddr::Ip(addr)
		});
		EndpointAddr::from_parts(ep.id(), addrs)
	}

	pub(crate) async fn connected_pair() -> (Endpoint, Endpoint, Connection, Connection) {
		let client = endpoint(SecretKey::generate(), false).await;
		let agent = endpoint(SecretKey::generate(), true).await;
		let accepting = agent.clone();
		let server = tokio::spawn(async move {
			accepting
				.accept()
				.await
				.expect("incoming")
				.accept()
				.expect("accept")
				.await
				.expect("connecting")
		});
		let client_conn = client
			.connect(loopback_addr(&agent), REMOWT_ALPN)
			.await
			.expect("connect");
		let agent_conn = server.await.expect("server task");
		(client, agent, client_conn, agent_conn)
	}

	#[test]
	fn endpoint_addresses_survive_the_wire() {
		let id = SecretKey::generate().public();
		let addr = EndpointAddr::from_parts(
			id,
			[
				TransportAddr::Ip("192.0.2.7:4433".parse().unwrap()),
				TransportAddr::Ip("[2001:db8::1]:4433".parse().unwrap()),
				TransportAddr::Relay("https://relay.example/".parse().unwrap()),
			],
		);
		let wire = addr_to_wire(&addr);
		assert_eq!(wire.direct.len(), 2);
		assert_eq!(wire.relay.as_deref(), Some("https://relay.example/"));
		assert_eq!(addr_from_wire(&wire).unwrap(), addr);
	}

	#[test]
	fn direct_paths_beat_the_relay() {
		assert_eq!(path_tier(&AddrKind::IpV4), PathTier::Direct);
		assert_eq!(path_tier(&AddrKind::IpV6), PathTier::Direct);
		assert_eq!(path_tier(&AddrKind::Relay), PathTier::Relay);
		assert!(PathTier::Direct < PathTier::Relay);
	}

	#[tokio::test]
	async fn loopback_connection_is_direct() {
		let (_client, _agent, client_conn, agent_conn) = connected_pair().await;
		let (tx, mut rx) = mpsc::unbounded_channel();
		watch_direct(client_conn.clone(), move |direct| {
			let _ = tx.send(direct);
		});
		let direct = tokio::time::timeout(Duration::from_secs(5), async {
			loop {
				if rx.recv().await == Some(true) {
					break true;
				}
			}
		})
		.await
		.expect("direct path reported");
		assert!(direct);
		drop(agent_conn);
	}

	#[tokio::test]
	async fn dialer_opens_streams_on_the_live_connection() {
		let (_client, _agent, client_conn, agent_conn) = connected_pair().await;
		let rpc = Rpc::<BifConfig>::new(Address::User);
		let dialer = TunnelDialer::new(DatagramRouter::new(&rpc, crate::TEST_AGENT));
		assert!(dialer.open("test").await.is_err());
		dialer.set_conn(client_conn);
		let acceptor = tokio::spawn(async move {
			let (_send, mut recv) = agent_conn.accept_bi().await.expect("accept_bi");
			let mut buf = [0u8; 5];
			recv.read_exact(&mut buf).await.expect("read");
			buf
		});
		let mut stream = dialer.open("test").await.expect("open");
		tokio::io::AsyncWriteExt::write_all(&mut stream, b"hello")
			.await
			.expect("write");
		tokio::io::AsyncWriteExt::flush(&mut stream)
			.await
			.expect("flush");
		let got = tokio::time::timeout(Duration::from_secs(5), acceptor)
			.await
			.expect("accepted")
			.expect("acceptor");
		assert_eq!(&got, b"hello");
	}

	#[tokio::test]
	async fn datagrams_use_iroh_when_direct() {
		let (_client, _agent, client_conn, agent_conn) = connected_pair().await;
		let rpc = Rpc::<BifConfig>::new(Address::User);
		let router = DatagramRouter::new(&rpc, crate::TEST_AGENT);
		router.set_conn(client_conn);
		router.set_direct(true);
		router.send(7, 42, b"ping").expect("send");
		let datagram = tokio::time::timeout(Duration::from_secs(5), agent_conn.read_datagram())
			.await
			.expect("datagram")
			.expect("read");
		assert_eq!(&datagram[..8], &7u64.to_be_bytes());
		assert_eq!(&datagram[16..], b"ping");
	}

	#[tokio::test]
	async fn datagrams_fall_back_inband_from_the_peer_only() {
		let user = Rpc::<BifConfig>::new(Address::User);
		let agent = Rpc::<BifConfig>::new(crate::TEST_AGENT);
		let plugin = Rpc::<BifConfig>::new(Address::Plugin(crate::TEST_CONN, 1));
		crate::link::join(&user, &agent).await;
		crate::link::join(&plugin, &agent).await;
		let at_user = DatagramRouter::new(&user, crate::TEST_AGENT);
		let at_agent = DatagramRouter::new(&agent, Address::User);
		let at_plugin = DatagramRouter::new(&plugin, crate::TEST_AGENT);
		let mut sessions = at_agent.register(7);
		tokio::time::sleep(Duration::from_millis(200)).await;
		at_plugin.send(7, 1, b"forged").expect("send");
		at_user.send(7, 2, b"pong").expect("send");
		let (sub, payload) = tokio::time::timeout(Duration::from_secs(5), sessions.recv())
			.await
			.expect("datagram")
			.expect("open");
		assert_eq!((sub, &payload[..]), (2, &b"pong"[..]));
		tokio::time::sleep(Duration::from_millis(200)).await;
		assert!(
			sessions.try_recv().is_err(),
			"a datagram from a non-peer got through"
		);
	}
}
