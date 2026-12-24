use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::{fmt, io};

use bifrostlink::hello::{self, HelloError, Link};
use bifrostlink::{Port, Rpc, Rtt};
use bytes::{Buf as _, BufMut as _, Bytes, BytesMut};
use rand::Rng as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::select;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, warn};

use crate::generated::remowt::session::service::{
	Client as SessionClient, Server as SessionServer,
};
use crate::link::{self, trusted};
use crate::{Address, BifConfig};

pub const HOST_HELLO: [u8; 8] = *b"\xffrmwt-h\x03";
pub const AGENT_HELLO: [u8; 8] = *b"\xfermwt-a\x03";
pub const SESSION_VERSION: u8 = HOST_HELLO[7];
pub const HOST_HELLO_LEN: usize = 16;
pub const AGENT_HELLO_LEN: usize = 16;
pub const MAX_FRAME: usize = 64 << 20;

const SERIAL_POLL: Duration = Duration::from_millis(200);
const HANDSHAKE_RETRY: Duration = Duration::from_secs(3);
const PORT_QUEUE: usize = 16;
const PING_INTERVAL: Duration = Duration::from_secs(5);
pub const HOST_SILENCE: Duration = Duration::from_secs(15);

#[derive(Debug)]
enum Event {
	Frame(Bytes),
	HostHello(u64),
	AgentHello(u64),
	Mismatch(VersionMismatch),
	Garbage,
	Eof,
	PortClosed,
	Linked(Address),
	NotLinked(HelloError),
	HostGone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
	Host,
	Agent,
}

impl fmt::Display for Side {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Side::Host => "host",
			Side::Agent => "agent",
		})
	}
}

#[derive(Debug, PartialEq, Eq)]
pub struct VersionMismatch {
	pub peer: Side,
	pub theirs: u8,
}

impl fmt::Display for VersionMismatch {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let ours = match self.peer {
			Side::Host => Side::Agent,
			Side::Agent => Side::Host,
		};
		write!(
			f,
			"remowt session version mismatch: the {} speaks version {}, this {ours} speaks version {SESSION_VERSION}",
			self.peer, self.theirs
		)
	}
}

impl std::error::Error for VersionMismatch {}

fn starts_hello(byte: u8) -> bool {
	byte == HOST_HELLO[0] || byte == AGENT_HELLO[0]
}

fn other_version(bytes: &[u8], hello: &[u8; 8]) -> Option<u8> {
	(bytes[..7] == hello[..7] && bytes[7] != hello[7] && !starts_hello(bytes[7]))
		.then_some(bytes[7])
}

fn hello(magic: &[u8; 8], nonce: u64) -> Bytes {
	let mut out = BytesMut::with_capacity(HOST_HELLO_LEN);
	out.put_slice(magic);
	out.put_u64(nonce);
	out.freeze()
}

pub fn host_hello(nonce: u64) -> Bytes {
	hello(&HOST_HELLO, nonce)
}

pub fn agent_hello(echo: u64) -> Bytes {
	hello(&AGENT_HELLO, echo)
}

fn frame(msg: &[u8]) -> io::Result<Bytes> {
	if msg.len() > MAX_FRAME {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			format!("message of {} bytes is over the frame limit", msg.len()),
		));
	}
	let mut out = BytesMut::with_capacity(4 + msg.len());
	out.put_u32(msg.len() as u32);
	out.put_slice(msg);
	Ok(out.freeze())
}

struct Reader<R> {
	inner: R,
	buf: BytesMut,
	heard: Instant,
}

impl<R: AsyncRead + Unpin> Reader<R> {
	fn new(inner: R) -> Self {
		Self {
			inner,
			buf: BytesMut::new(),
			heard: Instant::now(),
		}
	}

	async fn fill(&mut self, want: usize) -> io::Result<bool> {
		self.buf.reserve(want.max(4096));
		let read = self.inner.read_buf(&mut self.buf).await?;
		if read > 0 {
			self.heard = Instant::now();
		}
		Ok(read > 0)
	}

	async fn need(&mut self, n: usize) -> io::Result<bool> {
		while self.buf.len() < n {
			let want = n - self.buf.len();
			if !self.fill(want).await? {
				return Ok(false);
			}
		}
		Ok(true)
	}

	async fn scan(&mut self, magic: &[u8], total: usize) -> io::Result<Option<Bytes>> {
		loop {
			if let Some(pos) = self.buf.windows(magic.len()).position(|w| w == magic) {
				self.buf.advance(pos);
				if !self.need(magic.len() + 1).await? {
					return Ok(None);
				}
				if starts_hello(self.buf[magic.len()]) {
					self.buf.advance(magic.len());
					continue;
				}
				if !self.need(total).await? {
					return Ok(None);
				}
				return Ok(Some(self.buf.split_to(total).freeze()));
			}
			let keep = magic.len() - 1;
			if self.buf.len() > keep {
				let drop = self.buf.len() - keep;
				self.buf.advance(drop);
			}
			if !self.fill(4096).await? {
				return Ok(None);
			}
		}
	}

	async fn next(&mut self) -> io::Result<Event> {
		if !self.need(4).await? {
			return Ok(Event::Eof);
		}
		match self.buf[0] {
			0xff => {
				if !self.need(HOST_HELLO_LEN).await? {
					return Ok(Event::Eof);
				}
				if let Some(theirs) = other_version(&self.buf, &HOST_HELLO) {
					self.buf.advance(HOST_HELLO_LEN);
					return Ok(Event::Mismatch(VersionMismatch {
						peer: Side::Host,
						theirs,
					}));
				}
				if self.buf[..8] != HOST_HELLO {
					return Ok(Event::Garbage);
				}
				self.buf.advance(8);
				Ok(Event::HostHello(self.buf.get_u64()))
			}
			0xfe => {
				if !self.need(AGENT_HELLO_LEN).await? {
					return Ok(Event::Eof);
				}
				if let Some(theirs) = other_version(&self.buf, &AGENT_HELLO) {
					self.buf.advance(AGENT_HELLO_LEN);
					return Ok(Event::Mismatch(VersionMismatch {
						peer: Side::Agent,
						theirs,
					}));
				}
				if self.buf[..8] != AGENT_HELLO {
					return Ok(Event::Garbage);
				}
				self.buf.advance(8);
				Ok(Event::AgentHello(self.buf.get_u64()))
			}
			_ => {
				let len = u32::from_be_bytes(self.buf[..4].try_into().expect("4 bytes")) as usize;
				if len > MAX_FRAME {
					return Ok(Event::Garbage);
				}
				if !self.need(4 + len).await? {
					return Ok(Event::Eof);
				}
				self.buf.advance(4);
				Ok(Event::Frame(self.buf.split_to(len).freeze()))
			}
		}
	}
}

struct Outgoing {
	epoch: u64,
	bytes: Bytes,
}

struct Writer {
	tx: mpsc::Sender<Outgoing>,
	epoch: Arc<AtomicU64>,
	task: JoinHandle<()>,
}

impl Writer {
	fn spawn<W: AsyncWrite + Unpin + Send + 'static>(mut inner: W) -> Self {
		let (tx, mut rx) = mpsc::channel::<Outgoing>(PORT_QUEUE);
		let epoch = Arc::new(AtomicU64::new(0));
		let current = epoch.clone();
		let task = tokio::spawn(async move {
			while let Some(out) = rx.recv().await {
				if out.epoch < current.load(Ordering::Acquire) {
					continue;
				}
				let written = async {
					inner.write_all(&out.bytes).await?;
					inner.flush().await
				};
				if let Err(e) = written.await {
					debug!("session write failed: {e}");
				}
			}
		});
		Self { tx, epoch, task }
	}

	fn next_epoch(&self) -> u64 {
		self.epoch.fetch_add(1, Ordering::AcqRel) + 1
	}

	async fn send(&self, epoch: u64, bytes: Bytes) {
		let _ = self.tx.send(Outgoing { epoch, bytes }).await;
	}
}

impl Drop for Writer {
	fn drop(&mut self) {
		self.task.abort();
	}
}

struct Session {
	incoming: mpsc::Sender<Bytes>,
	closed: oneshot::Receiver<()>,
	linking: Option<Linking>,
	keepalive: Option<JoinHandle<()>>,
}

impl Drop for Session {
	fn drop(&mut self) {
		if let Some(task) = &self.keepalive {
			task.abort();
		}
		if let Some(task) = &self.linking {
			task.abort();
		}
	}
}

type Linking = JoinHandle<Result<Address, HelloError>>;

/// The outcome of the link, once.
async fn linked(linking: &mut Option<Linking>) -> Event {
	let Some(task) = linking else {
		return std::future::pending().await;
	};
	let outcome = task.await;
	*linking = None;
	match outcome {
		Ok(Ok(agent)) => Event::Linked(agent),
		Ok(Err(e)) => Event::NotLinked(e),
		Err(_) => Event::PortClosed,
	}
}

fn session_port(
	epoch: u64,
	out: mpsc::Sender<Outgoing>,
	link: impl FnOnce(Port) -> Linking,
) -> Session {
	let (incoming, mut incoming_rx) = mpsc::channel::<Bytes>(PORT_QUEUE);
	let (closed_tx, closed) = oneshot::channel::<()>();
	let port = Port::new(move |mut rx, tx| async move {
		let _closed = closed_tx;
		let send = async {
			while let Some(msg) = rx.recv().await {
				let bytes = match frame(&msg) {
					Ok(bytes) => bytes,
					Err(e) => {
						warn!("ending the session: {e}");
						break;
					}
				};
				if out.send(Outgoing { epoch, bytes }).await.is_err() {
					break;
				}
			}
		};
		let recv = async {
			while let Some(msg) = incoming_rx.recv().await {
				if tx.send(msg).await.is_err() {
					break;
				}
			}
		};
		select! {
			_ = send => {},
			_ = recv => {},
		}
	});
	Session {
		incoming,
		closed,
		linking: Some(link(port)),
		keepalive: None,
	}
}

async fn silent_until(deadline: Option<Instant>) {
	match deadline {
		Some(deadline) => sleep_until(deadline).await,
		None => std::future::pending().await,
	}
}

async fn next_event<R: AsyncRead + Unpin>(
	reader: &mut Reader<R>,
	session: &mut Session,
) -> io::Result<Event> {
	loop {
		let linking = session.linking.is_some();
		let deadline = session
			.keepalive
			.as_ref()
			.map(|_| reader.heard + HOST_SILENCE);
		select! {
			biased;
			event = linked(&mut session.linking) => return Ok(event),
			_ = &mut session.closed, if !linking => return Ok(Event::PortClosed),
			event = reader.next() => return event,
			_ = silent_until(deadline) => {
				if reader.heard + HOST_SILENCE <= Instant::now() {
					return Ok(Event::HostGone);
				}
			}
		}
	}
}

fn keepalive(rpc: &Rpc<BifConfig>) -> JoinHandle<()> {
	let client = SessionClient::<BifConfig>::new(rpc.remote(Address::User));
	tokio::spawn(async move {
		loop {
			sleep(PING_INTERVAL).await;
			let _ = timeout(HOST_SILENCE, client.ping()).await;
		}
	})
}

struct Keepalive;

impl SessionServer<BifConfig> for Keepalive {
	async fn ping(&self, _from: Address) -> Result<(), crate::Error> {
		Ok(())
	}
}

pub fn serve_keepalive(rpc: &Rpc<BifConfig>) {
	Keepalive.register_endpoints(rpc);
}

async fn reach_agent(rpc: Rpc<BifConfig>, port: Port) -> Result<Address, HelloError> {
	let link = hello::connect(port, &trusted(), Some(&rpc.me())).await?;
	let agent = link.peer().clone();
	if !matches!(agent, Address::Agent(_) | Address::AgentPrivileged(_)) {
		return Err(HelloError::Unacceptable(format!(
			"{agent:?} isn't an agent"
		)));
	}
	replace_link(&rpc, link)?;
	Ok(agent)
}

async fn reach_host(rpc: Rpc<BifConfig>, port: Port) -> Result<Address, HelloError> {
	let link = link::accept(port, &trusted(), &rpc.me(), &Address::User).await?;
	replace_link(&rpc, link)?;
	Ok(Address::User)
}

fn replace_link(rpc: &Rpc<BifConfig>, link: Link<Address>) -> Result<(), HelloError> {
	rpc.replace_link(link, Rtt(0))
		.map_err(|e| HelloError::Unacceptable(e.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Medium {
	Serial,
	Connection,
}

pub async fn serve_agent<R, W>(
	rpc: &Rpc<BifConfig>,
	reader: R,
	writer: W,
	medium: Medium,
	on_end: &(dyn Fn() + Sync),
) -> io::Result<()>
where
	R: AsyncRead + Unpin,
	W: AsyncWrite + Unpin + Send + 'static,
{
	let announce = agent_hello(0);
	let writer = Writer::spawn(writer);
	if medium == Medium::Serial {
		writer.send(0, announce.clone()).await;
	}
	let mut reader = Reader::new(reader);
	let mut session: Option<Session> = None;
	let end = |session: &mut Option<Session>| {
		if session.take().is_some() {
			rpc.remove_direct(Address::User);
			on_end();
			debug!("session ended");
		}
	};
	let result: io::Result<()> = async {
		loop {
			let event = if let Some(current) = &mut session {
				next_event(&mut reader, current).await?
			} else {
				match reader.scan(&HOST_HELLO[..7], HOST_HELLO_LEN).await? {
					Some(mut hello) => match other_version(&hello, &HOST_HELLO) {
						Some(theirs) => Event::Mismatch(VersionMismatch {
							peer: Side::Host,
							theirs,
						}),
						None => {
							hello.advance(8);
							Event::HostHello(hello.get_u64())
						}
					},
					None => Event::Eof,
				}
			};
			match event {
				Event::HostHello(nonce) => {
					end(&mut session);
					let epoch = writer.next_epoch();
					writer.send(epoch, agent_hello(nonce)).await;
					let mut next = session_port(epoch, writer.tx.clone(), |port| {
						tokio::spawn(reach_host(rpc.clone(), port))
					});
					if medium == Medium::Serial {
						next.keepalive = Some(keepalive(rpc));
					}
					session = Some(next);
					debug!("session {epoch} started");
				}
				Event::Linked(_) => debug!("linked to the host"),
				Event::NotLinked(e) => {
					warn!("no link to the host: {e}");
					end(&mut session);
					writer.send(writer.next_epoch(), announce.clone()).await;
				}
				Event::Frame(msg) => {
					if let Some(current) = &session
						&& current.incoming.send(msg).await.is_err()
						&& current.linking.is_none()
					{
						end(&mut session);
					}
				}
				Event::PortClosed => {
					debug!("the link dropped the session, asking the host to start over");
					end(&mut session);
					writer.send(writer.next_epoch(), announce.clone()).await;
				}
				Event::HostGone => {
					warn!("nothing from the host for {HOST_SILENCE:?}, ending the session");
					end(&mut session);
					writer.send(writer.next_epoch(), announce.clone()).await;
				}
				Event::Mismatch(refused) if refused.peer == Side::Host => {
					end(&mut session);
					if medium == Medium::Connection {
						return Err(io::Error::new(io::ErrorKind::InvalidData, refused));
					}
					warn!("{refused}");
				}
				Event::AgentHello(_) | Event::Mismatch(_) | Event::Garbage => {
					warn!("unexpected bytes on the session, waiting for the host to start over");
					end(&mut session);
				}
				Event::Eof => {
					end(&mut session);
					match medium {
						Medium::Connection => return Ok(()),
						Medium::Serial => tokio::time::sleep(SERIAL_POLL).await,
					}
				}
			}
		}
	}
	.await;
	end(&mut session);
	result
}

pub struct HostLink {
	pub agent: watch::Receiver<Option<Address>>,
	task: JoinHandle<io::Result<()>>,
}

impl HostLink {
	pub async fn connected(&mut self) -> Option<Address> {
		self.agent
			.wait_for(Option::is_some)
			.await
			.ok()
			.and_then(|a| a.clone())
	}

	pub async fn closed(&mut self) -> io::Result<()> {
		match (&mut self.task).await {
			Ok(result) => result,
			Err(e) => Err(io::Error::other(e)),
		}
	}
}

impl Drop for HostLink {
	fn drop(&mut self) {
		self.task.abort();
	}
}

pub fn connect_host<R, W>(rpc: Rpc<BifConfig>, reader: R, writer: W) -> HostLink
where
	R: AsyncRead + Unpin + Send + 'static,
	W: AsyncWrite + Unpin + Send + 'static,
{
	let (agent_tx, agent) = watch::channel(None);
	let task = tokio::spawn(host_loop(rpc, reader, writer, agent_tx));
	HostLink { agent, task }
}

async fn host_loop<R, W>(
	rpc: Rpc<BifConfig>,
	reader: R,
	writer: W,
	agent_tx: watch::Sender<Option<Address>>,
) -> io::Result<()>
where
	R: AsyncRead + Unpin,
	W: AsyncWrite + Unpin + Send + 'static,
{
	let writer = Writer::spawn(writer);
	let mut reader = Reader::new(reader);
	let mut nonce = rand::rng().next_u64();
	writer.send(writer.next_epoch(), host_hello(nonce)).await;
	let mut session: Option<Session> = None;
	let mut linked: Option<Address> = None;
	let unlink = |linked: &mut Option<Address>| {
		if let Some(agent) = linked.take() {
			debug!("{agent:?} is gone");
			rpc.remove_direct(agent);
		}
		agent_tx.send_replace(None);
	};
	loop {
		let event = if let Some(current) = &mut session {
			next_event(&mut reader, current).await?
		} else {
			match timeout(
				HANDSHAKE_RETRY,
				reader.scan(&AGENT_HELLO[..7], AGENT_HELLO_LEN),
			)
			.await
			{
				Ok(Ok(Some(hello))) => match other_version(&hello, &AGENT_HELLO) {
					Some(theirs) => Event::Mismatch(VersionMismatch {
						peer: Side::Agent,
						theirs,
					}),
					None => Event::AgentHello((&hello[8..]).get_u64()),
				},
				Ok(Ok(None)) => Event::Eof,
				Ok(Err(e)) => return Err(e),
				Err(_) => {
					debug!("no answer from the agent, saying hello again");
					nonce = rand::rng().next_u64();
					writer.send(writer.next_epoch(), host_hello(nonce)).await;
					continue;
				}
			}
		};
		match event {
			Event::AgentHello(echo) if session.is_none() => {
				if echo != nonce {
					continue;
				}
				session = Some(session_port(
					writer.next_epoch(),
					writer.tx.clone(),
					|port| tokio::spawn(reach_agent(rpc.clone(), port)),
				));
			}
			Event::Linked(agent) => {
				debug!("connected to {agent:?}");
				linked = Some(agent.clone());
				agent_tx.send_replace(Some(agent));
			}
			Event::NotLinked(e @ (HelloError::Refused(_) | HelloError::Unacceptable(_))) => {
				return Err(io::Error::new(io::ErrorKind::InvalidData, e));
			}
			Event::Frame(msg) => {
				let delivered = match &session {
					Some(current) => current.incoming.send(msg).await.is_ok(),
					None => true,
				};
				if !delivered && session.as_ref().is_some_and(|s| s.linking.is_none()) {
					session = None;
					unlink(&mut linked);
					nonce = rand::rng().next_u64();
					writer.send(writer.next_epoch(), host_hello(nonce)).await;
				}
			}
			Event::Eof => {
				drop(session);
				unlink(&mut linked);
				return Ok(());
			}
			Event::Mismatch(refused) if refused.peer == Side::Agent => {
				drop(session);
				unlink(&mut linked);
				return Err(io::Error::new(io::ErrorKind::InvalidData, refused));
			}
			Event::AgentHello(_)
			| Event::Mismatch(_)
			| Event::HostHello(_)
			| Event::Garbage
			| Event::PortClosed
			| Event::NotLinked(_)
			| Event::HostGone => {
				session = None;
				unlink(&mut linked);
				nonce = rand::rng().next_u64();
				writer.send(writer.next_epoch(), host_hello(nonce)).await;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::AtomicUsize;
	use std::time::Duration;

	use bifrostlink::Rpc;
	use tokio::io::{DuplexStream, duplex};
	use tokio::time::timeout;

	use super::*;
	use crate::{BifConfig, ConnId, TEST_AGENT};

	const WAIT: Duration = Duration::from_secs(10);

	fn other_agent() -> Address {
		Address::AgentPrivileged(ConnId(uuid::Uuid::from_u128(7)))
	}

	async fn read_exact(s: &mut DuplexStream, n: usize) -> Vec<u8> {
		let mut buf = vec![0; n];
		timeout(WAIT, s.read_exact(&mut buf))
			.await
			.expect("in time")
			.expect("read");
		buf
	}

	async fn read_frame(s: &mut DuplexStream) -> Bytes {
		let len = read_exact(s, 4).await;
		let len = u32::from_be_bytes(len.try_into().expect("4 bytes"));
		read_exact(s, len as usize).await.into()
	}

	/// Links by hand, over frames that are read and written in the only possible order.
	async fn link_by_hand(s: &mut DuplexStream, me: Address, writes_first: bool) {
		let linked = greet(s, me, writes_first, 2).await;
		timeout(WAIT, linked)
			.await
			.expect("in time")
			.expect("joined")
			.expect("linked");
	}

	async fn greet(
		s: &mut DuplexStream,
		me: Address,
		writes_first: bool,
		reads: usize,
	) -> JoinHandle<Result<Link<Address>, HelloError>> {
		let (feed, mut fed) = mpsc::unbounded_channel::<Bytes>();
		let (out, mut sent) = mpsc::unbounded_channel::<Bytes>();
		let port = Port::new(move |mut rx, tx| async move {
			loop {
				select! {
					Some(message) = rx.recv() => drop(out.send(message)),
					Some(message) = fed.recv() => drop(tx.send(message).await),
					else => break,
				}
			}
		});
		let linked = tokio::spawn(async move {
			if writes_first {
				hello::connect(port, &trusted(), Some(&me)).await
			} else {
				link::accept(port, &trusted(), &me, &Address::User).await
			}
		});
		let writes = if writes_first { [1, 1] } else { [0, 2] };
		for (round, count) in writes.into_iter().enumerate() {
			for _ in 0..count {
				let message = sent.recv().await.expect("a message");
				s.write_all(&frame(&message).expect("short"))
					.await
					.expect("write");
			}
			if round < reads {
				let message = read_frame(s).await;
				feed.send(message).expect("still linking");
			}
		}
		linked
	}

	async fn read_agent_hello(s: &mut DuplexStream) -> u64 {
		let mut window = Vec::new();
		loop {
			let mut byte = [0u8];
			timeout(WAIT, s.read_exact(&mut byte))
				.await
				.expect("in time")
				.expect("read");
			window.push(byte[0]);
			if window.ends_with(&AGENT_HELLO) {
				let echo = read_exact(s, 8).await;
				return u64::from_be_bytes(echo.try_into().expect("8 bytes"));
			}
		}
	}

	async fn read_host_hello(s: &mut DuplexStream) -> u64 {
		let hello = read_exact(s, HOST_HELLO_LEN).await;
		assert_eq!(hello[..8], HOST_HELLO);
		u64::from_be_bytes(hello[8..].try_into().expect("8 bytes"))
	}

	fn spawn_agent(
		rpc: Rpc<BifConfig>,
		stream: DuplexStream,
		medium: Medium,
	) -> JoinHandle<io::Result<()>> {
		tokio::spawn(async move {
			let (r, w) = tokio::io::split(stream);
			serve_agent(&rpc, r, w, medium, &|| {}).await
		})
	}

	#[tokio::test]
	async fn handshake_links_host_and_agent() {
		let (host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let host = Rpc::<BifConfig>::new(Address::User);
		let _agent_task = spawn_agent(agent.clone(), agent_end, Medium::Connection);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host.clone(), r, w);
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
		timeout(WAIT, host.wait_for_connection_to(TEST_AGENT))
			.await
			.expect("in time")
			.unwrap_or_else(|_| panic!("no route"));
		timeout(WAIT, agent.wait_for_connection_to(Address::User))
			.await
			.expect("in time")
			.unwrap_or_else(|_| panic!("no route"));
	}

	#[tokio::test]
	async fn stale_bytes_before_the_hellos_are_skipped() {
		let (mut host_end, mut agent_end) = duplex(1 << 16);
		let mut stale_for_agent = vec![0u8, 0, 0, 3, 1, 2, 3, 0xff, b'r', b'm'];
		stale_for_agent.extend_from_slice(&host_hello(5)[..7]);
		host_end.write_all(&stale_for_agent).await.expect("write");
		let mut stale_for_host = agent_hello(42).to_vec();
		stale_for_host.extend_from_slice(&[0, 0, 0, 1, 9, 0xfe, b'x']);
		agent_end.write_all(&stale_for_host).await.expect("write");

		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let host = Rpc::<BifConfig>::new(Address::User);
		let _agent_task = spawn_agent(agent.clone(), agent_end, Medium::Connection);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host.clone(), r, w);
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
		timeout(WAIT, agent.wait_for_connection_to(Address::User))
			.await
			.expect("in time")
			.unwrap_or_else(|_| panic!("no route"));
	}

	#[tokio::test]
	async fn a_hello_split_across_reads_is_recognised() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let _agent_task = spawn_agent(agent, agent_end, Medium::Connection);
		for byte in host_hello(77).iter() {
			host_end.write_all(&[*byte]).await.expect("write");
			tokio::task::yield_now().await;
		}
		assert_eq!(read_agent_hello(&mut host_end).await, 77);
	}

	#[tokio::test]
	async fn an_oversize_length_ends_the_session_until_the_next_host_hello() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let _agent_task = spawn_agent(agent, agent_end, Medium::Connection);
		host_end.write_all(&host_hello(1)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 1);
		host_end
			.write_all(&[0x7f, 0xff, 0xff, 0xff, 1, 2, 3])
			.await
			.expect("write");
		host_end.write_all(&host_hello(2)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 2);
	}

	#[tokio::test]
	async fn a_host_hello_in_a_session_starts_a_new_one() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let _agent_task = spawn_agent(agent, agent_end, Medium::Connection);
		host_end.write_all(&host_hello(10)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 10);
		host_end.write_all(&host_hello(11)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 11);
	}

	#[tokio::test]
	async fn a_serial_agent_announces_itself() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let _agent_task = spawn_agent(agent, agent_end, Medium::Serial);
		assert_eq!(read_agent_hello(&mut host_end).await, 0);
	}

	#[tokio::test]
	async fn an_agent_that_starts_over_is_linked_again() {
		let (host_end, mut agent_end) = duplex(1 << 16);
		let host = Rpc::<BifConfig>::new(Address::User);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host, r, w);
		let first = read_host_hello(&mut agent_end).await;
		agent_end
			.write_all(&agent_hello(first))
			.await
			.expect("write");
		link_by_hand(&mut agent_end, TEST_AGENT, false).await;
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
		agent_end.write_all(&agent_hello(0)).await.expect("write");
		let second = read_host_hello(&mut agent_end).await;
		assert_ne!(first, second);
		agent_end
			.write_all(&agent_hello(second))
			.await
			.expect("write");
		link_by_hand(&mut agent_end, other_agent(), false).await;
		let agent = timeout(
			WAIT,
			link.agent.wait_for(|a| a.as_ref() == Some(&other_agent())),
		)
		.await
		.expect("in time")
		.expect("open")
		.clone();
		assert_eq!(agent, Some(other_agent()));
	}

	#[tokio::test(start_paused = true)]
	async fn the_host_says_hello_again_until_answered() {
		let (host_end, mut agent_end) = duplex(1 << 16);
		let host = Rpc::<BifConfig>::new(Address::User);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host, r, w);
		let first = read_host_hello(&mut agent_end).await;
		let second = read_host_hello(&mut agent_end).await;
		assert_ne!(first, second);
		agent_end
			.write_all(&agent_hello(first))
			.await
			.expect("write");
		agent_end
			.write_all(&agent_hello(second))
			.await
			.expect("write");
		link_by_hand(&mut agent_end, TEST_AGENT, false).await;
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
	}

	#[tokio::test]
	async fn a_connection_session_ends_at_eof() {
		let (host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let task = spawn_agent(agent, agent_end, Medium::Connection);
		drop(host_end);
		timeout(WAIT, task)
			.await
			.expect("in time")
			.expect("joined")
			.expect("clean end");
	}

	#[tokio::test]
	async fn an_agent_whose_link_drops_the_session_announces_itself() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let _agent_task = spawn_agent(agent.clone(), agent_end, Medium::Connection);
		host_end.write_all(&host_hello(3)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 3);
		link_by_hand(&mut host_end, Address::User, true).await;
		timeout(WAIT, agent.wait_for_connection_to(Address::User))
			.await
			.expect("in time")
			.unwrap_or_else(|_| panic!("no route"));
		agent.remove_direct(Address::User);
		assert_eq!(read_agent_hello(&mut host_end).await, 0);
		host_end.write_all(&host_hello(4)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 4);
	}

	#[tokio::test]
	async fn a_host_whose_link_drops_the_session_says_hello_again() {
		let (host_end, mut agent_end) = duplex(1 << 16);
		let host = Rpc::<BifConfig>::new(Address::User);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host.clone(), r, w);
		let first = read_host_hello(&mut agent_end).await;
		agent_end
			.write_all(&agent_hello(first))
			.await
			.expect("write");
		link_by_hand(&mut agent_end, TEST_AGENT, false).await;
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
		host.remove_direct(TEST_AGENT);
		let second = timeout(WAIT, read_host_hello(&mut agent_end))
			.await
			.expect("in time");
		assert_ne!(first, second);
		assert_eq!(*link.agent.borrow(), None);
	}

	#[tokio::test]
	async fn a_session_that_ends_or_is_replaced_tells_the_agent() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let ended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let counter = ended.clone();
		let task = tokio::spawn(async move {
			let (r, w) = tokio::io::split(agent_end);
			let on_end = move || {
				counter.fetch_add(1, Ordering::SeqCst);
			};
			serve_agent(&agent, r, w, Medium::Connection, &on_end).await
		});
		host_end.write_all(&host_hello(1)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 1);
		assert_eq!(ended.load(Ordering::SeqCst), 0);
		host_end.write_all(&host_hello(2)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 2);
		assert_eq!(ended.load(Ordering::SeqCst), 1);
		drop(host_end);
		timeout(WAIT, task)
			.await
			.expect("in time")
			.expect("joined")
			.expect("clean end");
		assert_eq!(ended.load(Ordering::SeqCst), 2);
	}

	fn counting_agent(
		stream: DuplexStream,
		medium: Medium,
	) -> (Arc<AtomicUsize>, JoinHandle<io::Result<()>>) {
		let ended = Arc::new(AtomicUsize::new(0));
		let counter = ended.clone();
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let task = tokio::spawn(async move {
			let (r, w) = tokio::io::split(stream);
			let on_end = move || {
				counter.fetch_add(1, Ordering::SeqCst);
			};
			serve_agent(&agent, r, w, medium, &on_end).await
		});
		(ended, task)
	}

	async fn ends_within(ended: &AtomicUsize, bound: Duration) -> bool {
		timeout(bound, async {
			while ended.load(Ordering::SeqCst) == 0 {
				sleep(Duration::from_millis(100)).await;
			}
		})
		.await
		.is_ok()
	}

	#[tokio::test(start_paused = true)]
	async fn a_silent_host_ends_a_serial_session_and_the_agent_announces_itself() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let (ended, _task) = counting_agent(agent_end, Medium::Serial);
		assert_eq!(read_agent_hello(&mut host_end).await, 0);
		host_end.write_all(&host_hello(1)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 1);
		link_by_hand(&mut host_end, Address::User, true).await;
		sleep(HOST_SILENCE - Duration::from_secs(1)).await;
		assert_eq!(ended.load(Ordering::SeqCst), 0);
		assert!(ends_within(&ended, Duration::from_secs(2)).await);
		assert_eq!(read_agent_hello(&mut host_end).await, 0);
		assert_eq!(ended.load(Ordering::SeqCst), 1);
	}

	#[tokio::test(start_paused = true)]
	async fn a_frame_trickling_in_keeps_a_serial_session() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let (ended, _task) = counting_agent(agent_end, Medium::Serial);
		assert_eq!(read_agent_hello(&mut host_end).await, 0);
		host_end.write_all(&host_hello(1)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 1);
		link_by_hand(&mut host_end, Address::User, true).await;
		host_end.write_all(&[0, 0, 0, 100]).await.expect("write");
		for _ in 0..12 {
			sleep(HOST_SILENCE / 2).await;
			host_end.write_all(&[0]).await.expect("write");
		}
		assert_eq!(ended.load(Ordering::SeqCst), 0);
		assert!(ends_within(&ended, HOST_SILENCE + Duration::from_secs(1)).await);
	}

	async fn a_linked_host_keeps_a_serial_session(answers_pings: bool) {
		let (host_end, agent_end) = duplex(1 << 16);
		let (ended, _task) = counting_agent(agent_end, Medium::Serial);
		let host = Rpc::<BifConfig>::new(Address::User);
		if answers_pings {
			serve_keepalive(&host);
		}
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host, r, w);
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
		sleep(HOST_SILENCE * 4).await;
		assert_eq!(ended.load(Ordering::SeqCst), 0);
		assert_eq!(*link.agent.borrow(), Some(TEST_AGENT));
	}

	#[tokio::test(start_paused = true)]
	async fn a_host_that_answers_pings_keeps_a_serial_session() {
		a_linked_host_keeps_a_serial_session(true).await;
	}

	#[tokio::test(start_paused = true)]
	async fn a_host_without_the_ping_handler_keeps_a_serial_session() {
		a_linked_host_keeps_a_serial_session(false).await;
	}

	#[tokio::test(start_paused = true)]
	async fn a_silent_host_keeps_a_connection_session() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let (ended, _task) = counting_agent(agent_end, Medium::Connection);
		host_end.write_all(&host_hello(1)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 1);
		link_by_hand(&mut host_end, Address::User, true).await;
		sleep(HOST_SILENCE * 4).await;
		assert_eq!(ended.load(Ordering::SeqCst), 0);
	}

	fn version_1(hello: Bytes) -> Vec<u8> {
		let mut old = hello.to_vec();
		old[7] = 1;
		old
	}

	#[tokio::test]
	async fn an_agent_refuses_a_host_hello_of_another_version() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let task = spawn_agent(agent, agent_end, Medium::Connection);
		host_end
			.write_all(&version_1(host_hello(1)))
			.await
			.expect("write");
		let refused = timeout(WAIT, task)
			.await
			.expect("in time")
			.expect("joined")
			.expect_err("refused");
		assert_eq!(
			refused.to_string(),
			"remowt session version mismatch: the host speaks version 1, this agent speaks version 3"
		);
		assert_eq!(
			refused
				.get_ref()
				.and_then(|e| e.downcast_ref::<VersionMismatch>()),
			Some(&VersionMismatch {
				peer: Side::Host,
				theirs: 1
			})
		);
	}

	#[tokio::test]
	async fn a_serial_agent_keeps_waiting_after_a_host_hello_of_another_version() {
		let (mut host_end, agent_end) = duplex(1 << 16);
		let agent = Rpc::<BifConfig>::new(TEST_AGENT);
		let task = spawn_agent(agent, agent_end, Medium::Serial);
		assert_eq!(read_agent_hello(&mut host_end).await, 0);
		host_end
			.write_all(&version_1(host_hello(1)))
			.await
			.expect("write");
		host_end.write_all(&host_hello(2)).await.expect("write");
		assert_eq!(read_agent_hello(&mut host_end).await, 2);
		assert!(!task.is_finished());
	}

	#[tokio::test]
	async fn a_host_refuses_an_agent_hello_of_another_version() {
		let (host_end, mut agent_end) = duplex(1 << 16);
		let host = Rpc::<BifConfig>::new(Address::User);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host, r, w);
		let nonce = read_host_hello(&mut agent_end).await;
		agent_end
			.write_all(&version_1(agent_hello(nonce)))
			.await
			.expect("write");
		let refused = timeout(WAIT, link.closed())
			.await
			.expect("in time")
			.expect_err("refused");
		assert_eq!(
			refused.to_string(),
			"remowt session version mismatch: the agent speaks version 1, this host speaks version 3"
		);
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			None
		);
	}

	#[tokio::test]
	async fn a_host_refuses_an_agent_of_another_version_that_takes_over_a_session() {
		let (host_end, mut agent_end) = duplex(1 << 16);
		let host = Rpc::<BifConfig>::new(Address::User);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host, r, w);
		let nonce = read_host_hello(&mut agent_end).await;
		agent_end
			.write_all(&agent_hello(nonce))
			.await
			.expect("write");
		link_by_hand(&mut agent_end, TEST_AGENT, false).await;
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
		agent_end
			.write_all(&version_1(agent_hello(0)))
			.await
			.expect("write");
		let refused = timeout(WAIT, link.closed())
			.await
			.expect("in time")
			.expect_err("refused");
		assert_eq!(
			refused
				.get_ref()
				.and_then(|e| e.downcast_ref::<VersionMismatch>()),
			Some(&VersionMismatch {
				peer: Side::Agent,
				theirs: 1
			})
		);
		assert_eq!(*link.agent.borrow(), None);
	}

	#[tokio::test]
	async fn a_peer_that_is_no_agent_ends_the_link_of_the_host() {
		let (host_end, mut agent_end) = duplex(1 << 16);
		let host = Rpc::<BifConfig>::new(Address::User);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host, r, w);
		let nonce = read_host_hello(&mut agent_end).await;
		agent_end
			.write_all(&agent_hello(nonce))
			.await
			.expect("write");
		let nobody = Address::Ephemeral(None, uuid::Uuid::from_u128(1));
		let _linking = greet(&mut agent_end, nobody, false, 1).await;
		let refused = timeout(WAIT, link.closed())
			.await
			.expect("in time")
			.expect_err("refused");
		assert!(refused.to_string().contains("isn't an agent"), "{refused}");
	}

	#[tokio::test(start_paused = true)]
	async fn an_agent_that_does_not_link_is_greeted_again() {
		let (host_end, mut agent_end) = duplex(1 << 16);
		let host = Rpc::<BifConfig>::new(Address::User);
		let (r, w) = tokio::io::split(host_end);
		let mut link = connect_host(host, r, w);
		let first = read_host_hello(&mut agent_end).await;
		agent_end
			.write_all(&agent_hello(first))
			.await
			.expect("write");
		let _unanswered = read_frame(&mut agent_end).await;
		sleep(Duration::from_secs(10)).await;
		let _refused = read_frame(&mut agent_end).await;
		let second = read_host_hello(&mut agent_end).await;
		agent_end
			.write_all(&agent_hello(second))
			.await
			.expect("write");
		link_by_hand(&mut agent_end, TEST_AGENT, false).await;
		assert_eq!(
			timeout(WAIT, link.connected()).await.expect("in time"),
			Some(TEST_AGENT)
		);
	}

	#[test]
	fn hellos_cannot_be_frame_lengths() {
		assert!(u32::from_be_bytes(HOST_HELLO[..4].try_into().unwrap()) as usize > MAX_FRAME);
		assert!(u32::from_be_bytes(AGENT_HELLO[..4].try_into().unwrap()) as usize > MAX_FRAME);
		assert_eq!(host_hello(1).len(), HOST_HELLO_LEN);
		assert_eq!(agent_hello(1).len(), AGENT_HELLO_LEN);
	}
}
