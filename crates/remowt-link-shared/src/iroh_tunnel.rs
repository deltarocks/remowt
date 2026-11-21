use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use std::{fmt, io};

use anyhow::Result;
use bytes::{Bytes, BytesMut};
use camino::Utf8PathBuf;
use futures::{SinkExt as _, StreamExt as _};
use iroh::endpoint::transports::{
	AddrKind, CustomEndpoint, CustomSender, CustomTransport, PathSelection, PathSelectionContext,
	PathSelector, RecvInfo, Transmit,
};
use iroh::endpoint::{
	Connection, PathEvent, QuicTransportConfig, RecvStream, SendStream, presets,
};
use iroh::{Endpoint, EndpointId, SecretKey};
use iroh_base::CustomAddr;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};
use tracing::{debug, info, warn};

use crate::stream_ledger::{Held, Ledger};

// "rmwtssh"
pub const REMOWT_SSH_TRANSPORT_ID: u64 = 0x_72_6d_77_74_73_73_68;

pub const REMOWT_ALPN: &[u8] = b"remowt/tunnel/0";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TunnelAddr {
	Unix(Utf8PathBuf),
	Iroh { token: u64 },
}

pub fn ssh_custom_addr(id: EndpointId) -> CustomAddr {
	CustomAddr::from((REMOWT_SSH_TRANSPORT_ID, &id.as_bytes()[..]))
}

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
	Tunnel,
}

fn path_tier(kind: &AddrKind) -> PathTier {
	match kind {
		AddrKind::IpV4 | AddrKind::IpV6 => PathTier::Direct,
		AddrKind::Relay => PathTier::Relay,
		AddrKind::Custom(REMOWT_SSH_TRANSPORT_ID) => PathTier::Tunnel,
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
				PathEvent::Selected { id, .. } => debug!(side, ?id, "iroh path selected by transport"),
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

pub async fn build_endpoint(
	secret: SecretKey,
	stream: impl TunnelPipe,
	remote: EndpointId,
	accept: bool,
) -> Result<(Endpoint, Arc<SshTransport>)> {
	let local = secret.public();
	let transport = Arc::new(SshTransport::new(stream, local, remote));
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
		)
		.add_custom_transport(transport.clone());
	if accept {
		builder = builder.alpns(vec![REMOWT_ALPN.to_vec()]);
	}
	Ok((builder.bind().await?, transport))
}

pub trait TunnelPipe: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static> TunnelPipe for T {}

pub struct SshTransport {
	local: CustomAddr,
	remote: CustomAddr,
	addrs: n0_watcher::Watchable<Vec<CustomAddr>>,
	endpoint: Mutex<Option<SshEndpointParts>>,
	sender: Arc<SshSender>,
	swap: mpsc::UnboundedSender<Box<dyn TunnelPipe>>,
}

struct SshEndpointParts {
	incoming: mpsc::UnboundedReceiver<BytesMut>,
}

impl fmt::Debug for SshTransport {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SshTransport").finish_non_exhaustive()
	}
}

impl SshTransport {
	fn new(stream: impl TunnelPipe, local: EndpointId, remote: EndpointId) -> Self {
		let (out_tx, out_rx) = mpsc::unbounded_channel::<Bytes>();
		let (in_tx, in_rx) = mpsc::unbounded_channel::<BytesMut>();
		let (swap_tx, swap_rx) = mpsc::unbounded_channel::<Box<dyn TunnelPipe>>();
		let _ = swap_tx.send(Box::new(stream));
		tokio::spawn(io_task(swap_rx, out_rx, in_tx));

		let local = ssh_custom_addr(local);
		Self {
			addrs: n0_watcher::Watchable::new(vec![local.clone()]),
			local,
			remote: ssh_custom_addr(remote),
			endpoint: Mutex::new(Some(SshEndpointParts { incoming: in_rx })),
			sender: Arc::new(SshSender { tx: out_tx }),
			swap: swap_tx,
		}
	}

	pub fn swap_stream(&self, stream: impl TunnelPipe) {
		if self.swap.send(Box::new(stream)).is_err() {
			warn!("ssh transport io task gone, cannot swap stream");
		}
	}
}

async fn io_task(
	mut swap: mpsc::UnboundedReceiver<Box<dyn TunnelPipe>>,
	mut out: mpsc::UnboundedReceiver<Bytes>,
	in_tx: mpsc::UnboundedSender<BytesMut>,
) {
	let mut swap_open = true;
	let mut next = swap.recv().await;
	while let Some(stream) = next {
		next = pump_stream(stream, &mut swap, &mut swap_open, &mut out, &in_tx).await;
	}
	debug!("ssh transport io task ended");
}

async fn pump_stream(
	stream: Box<dyn TunnelPipe>,
	swap: &mut mpsc::UnboundedReceiver<Box<dyn TunnelPipe>>,
	swap_open: &mut bool,
	out: &mut mpsc::UnboundedReceiver<Bytes>,
	in_tx: &mpsc::UnboundedSender<BytesMut>,
) -> Option<Box<dyn TunnelPipe>> {
	let (read, write) = tokio::io::split(stream);
	let mut reader = FramedRead::new(read, LengthDelimitedCodec::new());
	let mut writer = FramedWrite::new(write, LengthDelimitedCodec::new());
	loop {
		tokio::select! {
			replacement = swap.recv(), if *swap_open => {
				match replacement {
					Some(replacement) => {
						debug!("ssh transport stream swapped");
						return Some(replacement);
					}
					None => *swap_open = false,
				}
			}
			datagram = out.recv() => {
				let Some(datagram) = datagram else {
					return None;
				};
				if let Err(e) = writer.send(datagram).await {
					debug!("ssh transport write ended: {e}");
					break;
				}
			}
			frame = reader.next() => {
				match frame {
					Some(Ok(frame)) => {
						if in_tx.send(frame).is_err() {
							return None;
						}
					}
					Some(Err(e)) => {
						debug!("ssh transport read ended: {e}");
						break;
					}
					None => {
						debug!("ssh transport stream closed");
						break;
					}
				}
			}
		}
	}
	if *swap_open {
		debug!("ssh transport stream broken, waiting for replacement");
		swap.recv().await
	} else {
		None
	}
}

impl CustomTransport for SshTransport {
	fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
		let parts = self
			.endpoint
			.lock()
			.expect("not poisoned")
			.take()
			.ok_or_else(|| io::Error::other("ssh transport already bound"))?;
		Ok(Box::new(SshEndpoint {
			local: self.local.clone(),
			remote: self.remote.clone(),
			addrs: self.addrs.clone(),
			sender: self.sender.clone(),
			incoming: parts.incoming,
		}))
	}
}

struct SshEndpoint {
	local: CustomAddr,
	remote: CustomAddr,
	addrs: n0_watcher::Watchable<Vec<CustomAddr>>,
	sender: Arc<SshSender>,
	incoming: mpsc::UnboundedReceiver<BytesMut>,
}

impl fmt::Debug for SshEndpoint {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SshEndpoint").finish_non_exhaustive()
	}
}

impl CustomEndpoint for SshEndpoint {
	fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
		self.addrs.watch()
	}

	fn create_sender(&self) -> Arc<dyn CustomSender> {
		self.sender.clone()
	}

	fn poll_recv(
		&mut self,
		cx: &mut Context,
		bufs: &mut [io::IoSliceMut<'_>],
		metas: &mut [noq_udp::RecvMeta],
		recv_infos: &mut [RecvInfo],
	) -> Poll<io::Result<usize>> {
		assert_eq!(bufs.len(), metas.len());
		assert_eq!(bufs.len(), recv_infos.len());
		if bufs.is_empty() {
			return Poll::Ready(Ok(0));
		}
		let mut count = 0;
		while count < bufs.len() {
			match self.incoming.poll_recv(cx) {
				Poll::Ready(Some(frame)) => {
					let buf = &mut bufs[count];
					if buf.len() < frame.len() {
						warn!("ssh transport datagram {} > buf {}", frame.len(), buf.len());
						if count > 0 {
							break;
						}
						return Poll::Ready(Err(io::Error::other("datagram exceeds recv buffer")));
					}
					buf[..frame.len()].copy_from_slice(&frame);
					metas[count].len = frame.len();
					metas[count].stride = frame.len();
					recv_infos[count] =
						RecvInfo::new(self.remote.clone(), Some(self.local.clone()));
					count += 1;
				}
				Poll::Ready(None) => {
					if count > 0 {
						break;
					}
					return Poll::Ready(Err(io::Error::other("ssh transport closed")));
				}
				Poll::Pending => {
					if count > 0 {
						break;
					}
					return Poll::Pending;
				}
			}
		}
		Poll::Ready(Ok(count))
	}
}

#[derive(Debug)]
struct SshSender {
	tx: mpsc::UnboundedSender<Bytes>,
}

impl CustomSender for SshSender {
	fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
		addr.id() == REMOWT_SSH_TRANSPORT_ID
	}

	fn poll_send(
		&self,
		_cx: &mut Context,
		_dst: &CustomAddr,
		_src: Option<&CustomAddr>,
		transmit: &Transmit<'_>,
	) -> Poll<io::Result<()>> {
		let segment = transmit.segment_size.unwrap_or(transmit.contents.len());
		if segment == 0 || transmit.contents.is_empty() {
			return Poll::Ready(Ok(()));
		}
		for chunk in transmit.contents.chunks(segment) {
			if self.tx.send(Bytes::copy_from_slice(chunk)).is_err() {
				return Poll::Ready(Err(io::Error::other("ssh transport writer gone")));
			}
		}
		Poll::Ready(Ok(()))
	}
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

pub enum TunnelStream {
	Unix(UnixStream),
	Iroh(IrohBiStream),
}

impl AsyncRead for TunnelStream {
	fn poll_read(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		match self.get_mut() {
			TunnelStream::Unix(s) => Pin::new(s).poll_read(cx, buf),
			TunnelStream::Iroh(s) => Pin::new(s).poll_read(cx, buf),
		}
	}
}

impl AsyncWrite for TunnelStream {
	fn poll_write(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<io::Result<usize>> {
		match self.get_mut() {
			TunnelStream::Unix(s) => Pin::new(s).poll_write(cx, buf),
			TunnelStream::Iroh(s) => Pin::new(s).poll_write(cx, buf),
		}
	}
	fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		match self.get_mut() {
			TunnelStream::Unix(s) => Pin::new(s).poll_flush(cx),
			TunnelStream::Iroh(s) => Pin::new(s).poll_flush(cx),
		}
	}
	fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		match self.get_mut() {
			TunnelStream::Unix(s) => Pin::new(s).poll_shutdown(cx),
			TunnelStream::Iroh(s) => Pin::new(s).poll_shutdown(cx),
		}
	}
}

#[derive(Clone)]
pub struct TunnelDialer {
	conn: watch::Sender<Option<Connection>>,
	router: Arc<Mutex<Option<Arc<DatagramRouter>>>>,
	ledger: Ledger,
}

impl Default for TunnelDialer {
	fn default() -> Self {
		Self::new()
	}
}

impl TunnelDialer {
	pub fn new() -> Self {
		let (conn, _) = watch::channel(None);
		Self {
			conn,
			router: Arc::new(Mutex::new(None)),
			ledger: Ledger::default(),
		}
	}

	pub fn set_conn(&self, conn: Connection) {
		*self.router.lock().expect("lock") = Some(DatagramRouter::spawn(conn.clone()));
		self.conn.send_replace(Some(conn));
	}

	pub fn router(&self) -> Option<Arc<DatagramRouter>> {
		self.router.lock().expect("lock").clone()
	}

	pub fn has_live_conn(&self) -> bool {
		self.conn
			.borrow()
			.as_ref()
			.is_some_and(|c| c.close_reason().is_none())
	}

	pub async fn connect_tunnel(
		&self,
		addr: &TunnelAddr,
		purpose: &str,
	) -> io::Result<TunnelStream> {
		match addr {
			TunnelAddr::Unix(path) => {
				debug!(%path, purpose, "tunnel over forwarded unix socket");
				Ok(TunnelStream::Unix(UnixStream::connect(path).await?))
			}
			TunnelAddr::Iroh { token } => {
				debug!(token, purpose, "tunnel over iroh");
				let mut rx = self.conn.subscribe();
				let conn = tokio::time::timeout(
					Duration::from_secs(5),
					rx.wait_for(|c| c.as_ref().is_some_and(|c| c.close_reason().is_none())),
				)
				.await
				.map_err(|_| io::Error::other("timed out waiting for iroh connection"))?
				.map_err(|_| io::Error::other("iroh connection channel closed"))?
				.clone()
				.expect("is_some");
				// `open_bi` is documented as instantaneous "unless blocked by flow control", and that
				// exception is the whole problem: past the peer's concurrent stream limit it simply waits
				// for credit, with nothing to say why and no bound on how long. A caller cannot tell that
				// apart from a slow host, so it waits forever on what is really a full link.
				let waiting = self.ledger.wait(purpose);
				let (mut send, recv) = tokio::time::timeout(OPEN_STREAM_TIMEOUT, conn.open_bi())
					.await
					.map_err(|_| {
						io::Error::other(format!(
							"no stream to the peer within {OPEN_STREAM_TIMEOUT:?}; its concurrent \
							 stream limit is reached and nothing is releasing one [agent side: {}]",
							self.ledger.report()
						))
					})?
					.map_err(io::Error::other)?;
				drop(waiting);
				let held = self.ledger.hold(purpose);
				send.write_all(&token.to_be_bytes())
					.await
					.map_err(io::Error::other)?;
				Ok(TunnelStream::Iroh(IrohBiStream::new(send, recv, held)))
			}
		}
	}
}

const DGRAM_HEADER: usize = 16;

type DatagramRoutes = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<(u64, Bytes)>>>>;

pub struct DatagramRouter {
	conn: Connection,
	routes: DatagramRoutes,
}

impl DatagramRouter {
	pub fn spawn(conn: Connection) -> Arc<Self> {
		let routes: DatagramRoutes = Arc::new(Mutex::new(HashMap::new()));
		let read_routes = routes.clone();
		let read_conn = conn.clone();
		tokio::spawn(async move {
			loop {
				match read_conn.read_datagram().await {
					Ok(dg) if dg.len() >= DGRAM_HEADER => {
						let session = u64::from_be_bytes(dg[0..8].try_into().expect("8 bytes"));
						let sub = u64::from_be_bytes(dg[8..16].try_into().expect("8 bytes"));
						let payload = dg.slice(DGRAM_HEADER..);
						let tx = read_routes.lock().expect("lock").get(&session).cloned();
						if let Some(tx) = tx {
							let _ = tx.send((sub, payload));
						}
					}
					Ok(_) => {}
					Err(e) => {
						debug!("datagram read loop ended: {e}");
						break;
					}
				}
			}
		});
		Arc::new(Self { conn, routes })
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
		self.conn
			.send_datagram(buf.freeze())
			.map_err(io::Error::other)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use iroh::endpoint::presets;
	use iroh::{EndpointAddr, RelayMode, TransportAddr};

	async fn endpoint(
		secret: SecretKey,
		stream: impl TunnelPipe,
		remote: EndpointId,
		accept: bool,
	) -> (Endpoint, Arc<SshTransport>) {
		let local = secret.public();
		let transport = Arc::new(SshTransport::new(stream, local, remote));
		let mut builder = Endpoint::builder(presets::N0)
			.secret_key(secret)
			.relay_mode(RelayMode::Disabled)
			.clear_ip_transports()
			.add_custom_transport(transport.clone());
		if accept {
			builder = builder.alpns(vec![REMOWT_ALPN.to_vec()]);
		}
		(builder.bind().await.expect("bind"), transport)
	}

	#[test]
	fn ssh_transport_is_last_resort() {
		assert_eq!(path_tier(&AddrKind::IpV4), PathTier::Direct);
		assert_eq!(path_tier(&AddrKind::IpV6), PathTier::Direct);
		assert_eq!(path_tier(&AddrKind::Relay), PathTier::Relay);
		assert_eq!(
			path_tier(&AddrKind::Custom(REMOWT_SSH_TRANSPORT_ID)),
			PathTier::Tunnel
		);
		assert_eq!(path_tier(&AddrKind::Custom(0xdead)), PathTier::Relay);
		assert!(PathTier::Direct < PathTier::Relay);
		assert!(PathTier::Relay < PathTier::Tunnel);
	}

	#[tokio::test]
	async fn echo_over_ssh_transport() {
		let (client_pipe, agent_pipe) = tokio::io::duplex(256 * 1024);
		let client_secret = SecretKey::generate();
		let agent_secret = SecretKey::generate();
		let client_id = client_secret.public();
		let agent_id = agent_secret.public();

		let (client, _) = endpoint(client_secret, client_pipe, agent_id, false).await;
		let (agent, _) = endpoint(agent_secret, agent_pipe, client_id, true).await;

		let server = tokio::spawn(async move {
			let incoming = agent.accept().await.expect("incoming");
			let conn = incoming
				.accept()
				.expect("accept")
				.await
				.expect("connecting");
			assert_eq!(conn.remote_id(), client_id);
			let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
			let mut buf = [0u8; 5];
			recv.read_exact(&mut buf).await.expect("read");
			send.write_all(&buf).await.expect("write");
			send.finish().expect("finish");
			conn.closed().await;
		});

		let addr =
			EndpointAddr::from_parts(agent_id, [TransportAddr::Custom(ssh_custom_addr(agent_id))]);
		let conn = client.connect(addr, REMOWT_ALPN).await.expect("connect");
		assert_eq!(conn.remote_id(), agent_id);
		let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
		send.write_all(b"hello").await.expect("write");
		send.finish().expect("finish");
		let mut buf = [0u8; 5];
		recv.read_exact(&mut buf).await.expect("read");
		assert_eq!(&buf, b"hello");

		conn.close(0u32.into(), b"done");
		let _ = server.await;
	}

	#[tokio::test]
	async fn echo_survives_stream_swap() {
		let (client_pipe, agent_pipe) = tokio::io::duplex(256 * 1024);
		let client_secret = SecretKey::generate();
		let agent_secret = SecretKey::generate();
		let client_id = client_secret.public();
		let agent_id = agent_secret.public();

		let (client, client_transport) =
			endpoint(client_secret, client_pipe, agent_id, false).await;
		let (agent, agent_transport) = endpoint(agent_secret, agent_pipe, client_id, true).await;

		let server = tokio::spawn(async move {
			let incoming = agent.accept().await.expect("incoming");
			let conn = incoming
				.accept()
				.expect("accept")
				.await
				.expect("connecting");
			for _ in 0..2 {
				let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
				let mut buf = [0u8; 5];
				recv.read_exact(&mut buf).await.expect("read");
				send.write_all(&buf).await.expect("write");
				send.finish().expect("finish");
			}
			conn.closed().await;
		});

		let addr =
			EndpointAddr::from_parts(agent_id, [TransportAddr::Custom(ssh_custom_addr(agent_id))]);
		let conn = client.connect(addr, REMOWT_ALPN).await.expect("connect");

		let echo = async |payload: &[u8; 5]| {
			let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
			send.write_all(payload).await.expect("write");
			send.finish().expect("finish");
			let mut buf = [0u8; 5];
			recv.read_exact(&mut buf).await.expect("read");
			buf
		};

		assert_eq!(&echo(b"hello").await, b"hello");

		let (new_client_pipe, new_agent_pipe) = tokio::io::duplex(256 * 1024);
		client_transport.swap_stream(new_client_pipe);
		agent_transport.swap_stream(new_agent_pipe);

		assert_eq!(
			&tokio::time::timeout(Duration::from_secs(10), echo(b"world"))
				.await
				.expect("echo after swap timed out"),
			b"world"
		);

		conn.close(0u32.into(), b"done");
		let _ = server.await;
	}

	#[tokio::test]
	async fn dgram_round_trip() {
		let (client_pipe, agent_pipe) = tokio::io::duplex(256 * 1024);
		let client_secret = SecretKey::generate();
		let agent_secret = SecretKey::generate();
		let client_id = client_secret.public();
		let agent_id = agent_secret.public();

		let (client, _) = endpoint(client_secret, client_pipe, agent_id, false).await;
		let (agent, _) = endpoint(agent_secret, agent_pipe, client_id, true).await;

		let server = tokio::spawn(async move {
			let incoming = agent.accept().await.expect("incoming");
			let conn = incoming
				.accept()
				.expect("accept")
				.await
				.expect("connecting");
			let router = DatagramRouter::spawn(conn);
			let mut rx = router.register(7);
			if let Some((sub, payload)) = rx.recv().await {
				router.send(7, sub, &payload).expect("send reply");
			}
			tokio::time::sleep(Duration::from_millis(200)).await;
		});

		let addr =
			EndpointAddr::from_parts(agent_id, [TransportAddr::Custom(ssh_custom_addr(agent_id))]);
		let conn = client.connect(addr, REMOWT_ALPN).await.expect("connect");
		let router = DatagramRouter::spawn(conn);
		let mut rx = router.register(7);
		router.send(7, 42, b"ping").expect("send");
		let (sub, payload) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
			.await
			.expect("datagram timed out")
			.expect("router closed");
		assert_eq!(sub, 42);
		assert_eq!(&payload[..], b"ping");
		let _ = server.await;
	}

	async fn connected_pair() -> (Endpoint, Endpoint, Connection, Connection) {
		let (client_pipe, agent_pipe) = tokio::io::duplex(256 * 1024);
		let client_secret = SecretKey::generate();
		let agent_secret = SecretKey::generate();
		let client_id = client_secret.public();
		let agent_id = agent_secret.public();

		let (client, _) = endpoint(client_secret, client_pipe, agent_id, false).await;
		let (agent, _) = endpoint(agent_secret, agent_pipe, client_id, true).await;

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
		let addr =
			EndpointAddr::from_parts(agent_id, [TransportAddr::Custom(ssh_custom_addr(agent_id))]);
		let client_conn = client.connect(addr, REMOWT_ALPN).await.expect("connect");
		let agent_conn = server.await.expect("server task");
		(client, agent, client_conn, agent_conn)
	}

	#[tokio::test]
	async fn dialer_skips_closed_connection() {
		let (_stale_client, _stale_agent, _stale_client_conn, stale_conn) = connected_pair().await;
		stale_conn.close(0u32.into(), b"stale");
		let (_client, _agent, client_conn, agent_conn) = connected_pair().await;

		let dialer = TunnelDialer::new();
		dialer.set_conn(stale_conn);
		let replacer = dialer.clone();
		tokio::spawn(async move {
			tokio::time::sleep(Duration::from_millis(100)).await;
			replacer.set_conn(agent_conn);
		});

		let acceptor = tokio::spawn(async move {
			let (_send, mut recv) = client_conn.accept_bi().await.expect("accept_bi");
			let mut buf = [0u8; 8];
			recv.read_exact(&mut buf).await.expect("read token");
			u64::from_be_bytes(buf)
		});

		let _stream = dialer
			.connect_tunnel(&TunnelAddr::Iroh { token: 42 }, "test")
			.await
			.expect("connect_tunnel");
		let token = tokio::time::timeout(Duration::from_secs(5), acceptor)
			.await
			.expect("token timed out")
			.expect("acceptor task");
		assert_eq!(token, 42);
	}
}
