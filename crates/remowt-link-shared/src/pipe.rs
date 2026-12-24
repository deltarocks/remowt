use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, Weak};

pub use bifrostlink::{
	Pipe, PipeAccept, PipeReadAccept, PipeReadStream, PipeReader, PipeStream, PipeWriteAccept,
	PipeWriteStream, PipeWriter,
};
use bifrostlink::{PipeCarrier, Rpc};
use futures::future::BoxFuture;
use iroh::endpoint::Connection;
use tracing::debug;

use crate::iroh_tunnel::{TunnelDialer, watch_direct};
use crate::{Address, BifConfig};

pub const IROH: &str = "iroh";
pub const IROH_RANK: u8 = 10;

pub struct IrohCarrier(pub Arc<TunnelDialer>);

impl PipeCarrier<BifConfig> for IrohCarrier {
	fn open<'a>(
		&'a self,
		_peer: &'a Address,
		hint: &'a str,
	) -> BoxFuture<'a, io::Result<PipeStream>> {
		Box::pin(async move { Ok(PipeStream::new(self.0.open(hint).await?)) })
	}
}

#[derive(Default)]
pub struct IrohCarriers(Mutex<HashMap<Address, Weak<TunnelDialer>>>);

impl IrohCarriers {
	pub fn add(&self, peer: Address, dialer: &Arc<TunnelDialer>) {
		let mut dialers = self.0.lock().expect("lock");
		dialers.retain(|_, dialer| dialer.strong_count() != 0);
		dialers.insert(peer, Arc::downgrade(dialer));
	}
}

impl PipeCarrier<BifConfig> for Arc<IrohCarriers> {
	fn open<'a>(
		&'a self,
		peer: &'a Address,
		hint: &'a str,
	) -> BoxFuture<'a, io::Result<PipeStream>> {
		Box::pin(async move {
			let dialer = self
				.0
				.lock()
				.expect("lock")
				.get(peer)
				.and_then(Weak::upgrade)
				.ok_or_else(|| io::Error::other(format!("no iroh tunnel to {peer:?}")))?;
			Ok(PipeStream::new(dialer.open(hint).await?))
		})
	}
}

pub fn serve_iroh(
	rpc: &Rpc<BifConfig>,
	dialer: &Arc<TunnelDialer>,
	conn: Connection,
	peer: Address,
) {
	let generation = dialer.set_conn(conn.clone());
	let weak = rpc.clone().downgrade();
	tokio::spawn({
		let conn = conn.clone();
		let dialer = dialer.clone();
		let weak = weak.clone();
		let peer = peer.clone();
		async move {
			loop {
				match conn.accept_bi().await {
					Ok((send, recv)) => {
						let Some(rpc) = weak.clone().upgrade() else {
							break;
						};
						let stream = dialer.accepted(send, recv, "pipe");
						rpc.accept_pipe_carrier(IROH, peer.clone(), PipeStream::new(stream));
					}
					Err(e) => {
						debug!("iroh accept loop ended: {e}");
						break;
					}
				}
			}
		}
	});
	let dialer = dialer.clone();
	watch_direct(conn, move |direct| {
		if !dialer.is_current(generation) {
			return;
		}
		dialer.router().set_direct(direct);
		if let Some(rpc) = weak.clone().upgrade() {
			rpc.set_pipe_carrier_available(IROH, &peer, direct);
		}
	});
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;
	use std::time::Duration;

	use bifrostlink::{Rpc, Rtt};
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

	use super::{IROH, IROH_RANK, IrohCarrier, Pipe, serve_iroh};
	use crate::generated::remowt::forward::service::{self, Error};
	use crate::generated::remowt::forward::{NoIroh, UnixListener};
	use crate::iroh_tunnel::tests::connected_pair;
	use crate::iroh_tunnel::{DatagramRouter, TunnelDialer};
	use crate::port::child_port;
	use crate::{Address, BifConfig};

	struct Echo;

	impl service::Server<BifConfig> for Echo {
		async fn connect_tcp(
			&self,
			_from: Address,
			tunnel: Pipe,
			_addr: String,
		) -> Result<(), Error> {
			let stream = tunnel
				.connect()
				.await
				.map_err(|e| bifrostlink::RpcError::Internal(e.to_string()))?;
			tokio::spawn(async move {
				let (mut r, mut w) = tokio::io::split(stream);
				let _ = tokio::io::copy(&mut r, &mut w).await;
				let _ = w.shutdown().await;
			});
			Ok(())
		}
		async fn open_udp(
			&self,
			_from: Address,
			_addr: String,
		) -> Result<bifrostlink::Resource<u64>, Error> {
			Err(NoIroh {}.into())
		}
		async fn connect_unix(
			&self,
			_from: Address,
			_tunnel: Pipe,
			_path: String,
		) -> Result<(), Error> {
			Err(NoIroh {}.into())
		}
		async fn listen_unix(&self, _from: Address, _path: String) -> Result<UnixListener, Error> {
			Err(NoIroh {}.into())
		}
	}

	fn linked() -> (Rpc<BifConfig>, Rpc<BifConfig>) {
		let user = Rpc::<BifConfig>::new(Address::User);
		let agent = Rpc::<BifConfig>::new(crate::TEST_AGENT);
		let (u, a) = tokio::io::duplex(1 << 20);
		let (ur, uw) = tokio::io::split(u);
		let (ar, aw) = tokio::io::split(a);
		user.add_direct(crate::TEST_AGENT, child_port(ur, uw), Rtt(0))
			.expect("fresh link");
		agent
			.add_direct(Address::User, child_port(ar, aw), Rtt(0))
			.expect("fresh link");
		(user, agent)
	}

	fn dialer(rpc: &Rpc<BifConfig>, peer: Address) -> Arc<TunnelDialer> {
		let dialer = Arc::new(TunnelDialer::new(DatagramRouter::new(rpc, peer)));
		rpc.add_pipe_carrier(IROH, IROH_RANK, IrohCarrier(dialer.clone()));
		dialer
	}

	#[tokio::test]
	async fn pipes_move_onto_a_direct_iroh_path() {
		let (user, agent) = linked();
		let user_dialer = dialer(&user, crate::TEST_AGENT);
		let agent_dialer = dialer(&agent, Address::User);
		service::Server::register_endpoints(Echo, &agent);
		let (_client_ep, _agent_ep, client_conn, agent_conn) = connected_pair().await;
		serve_iroh(&user, &user_dialer, client_conn, crate::TEST_AGENT);
		serve_iroh(&agent, &agent_dialer, agent_conn, Address::User);
		tokio::time::sleep(Duration::from_millis(200)).await;

		let (pipe, accept) = user
			.remote(crate::TEST_AGENT)
			.pipe("echo")
			.await
			.expect("offered");
		service::Client::new(user.remote(crate::TEST_AGENT))
			.connect_tcp(pipe, String::new())
			.await
			.expect("connect");
		let stream = tokio::time::timeout(Duration::from_secs(5), accept.accept())
			.await
			.expect("accepted")
			.expect("stream");
		let (mut reader, mut writer) = tokio::io::split(stream);
		let data: Vec<u8> = (0..4 << 20).map(|i: u32| (i * 7 + i / 13) as u8).collect();
		let expected = data.clone();
		let writing = tokio::spawn(async move {
			writer.write_all(&data).await.expect("write");
			writer.shutdown().await.expect("shutdown");
			writer
		});
		let mut got = Vec::new();
		tokio::time::timeout(Duration::from_secs(20), reader.read_to_end(&mut got))
			.await
			.expect("echoed")
			.expect("read");
		let _writer = writing.await.expect("writer");
		assert!(got == expected);
		let report = user_dialer.report();
		assert!(!report.contains(", 0 opened in total"), "{report}");
	}

	#[tokio::test]
	async fn the_user_does_not_carry_calls_between_connections() {
		let second = Address::Agent(crate::ConnId::generate());
		let user = Rpc::<BifConfig>::new(Address::User);
		let a = Rpc::<BifConfig>::new(Address::Agent(crate::ConnId::generate()));
		let b = Rpc::<BifConfig>::new(second.clone());
		for agent in [&a, &b] {
			let (u, g) = tokio::io::duplex(1 << 20);
			let (ur, uw) = tokio::io::split(u);
			let (gr, gw) = tokio::io::split(g);
			user.add_direct(agent.me(), child_port(ur, uw), Rtt(0))
				.expect("fresh link");
			agent
				.add_direct(Address::User, child_port(gr, gw), Rtt(0))
				.expect("fresh link");
		}
		service::Server::register_endpoints(Echo, &a);
		service::Server::register_endpoints(Echo, &b);
		let routed = tokio::time::timeout(
			Duration::from_secs(5),
			a.wait_for_connection_to(second.clone()),
		)
		.await
		.expect("routed in time");
		assert!(routed.is_ok());

		let refused = tokio::time::timeout(
			Duration::from_secs(5),
			service::Client::new(a.remote(second.clone())).open_udp(String::new()),
		)
		.await
		.expect("refusal reported");
		assert!(refused.is_err());

		for agent in [a.me(), second] {
			let answered = tokio::time::timeout(
				Duration::from_secs(5),
				service::Client::new(user.remote(agent)).open_udp(String::new()),
			)
			.await
			.expect("answered");
			assert!(matches!(answered, Err(Error::NoIroh(_))));
		}
	}

	struct Stash(tokio::sync::mpsc::UnboundedSender<Pipe>);

	impl service::Server<BifConfig> for Stash {
		async fn connect_tcp(
			&self,
			_from: Address,
			tunnel: Pipe,
			_addr: String,
		) -> Result<(), Error> {
			let _ = self.0.send(tunnel);
			Ok(())
		}
		async fn open_udp(
			&self,
			_from: Address,
			_addr: String,
		) -> Result<bifrostlink::Resource<u64>, Error> {
			Err(NoIroh {}.into())
		}
		async fn connect_unix(
			&self,
			_from: Address,
			_tunnel: Pipe,
			_path: String,
		) -> Result<(), Error> {
			Err(NoIroh {}.into())
		}
		async fn listen_unix(&self, _from: Address, _path: String) -> Result<UnixListener, Error> {
			Err(NoIroh {}.into())
		}
	}

	#[tokio::test]
	async fn the_user_brokers_a_pipe_between_connections() {
		let first = Address::Agent(crate::ConnId::generate());
		let second = Address::Agent(crate::ConnId::generate());
		let user = Rpc::<BifConfig>::new(Address::User);
		let a = Rpc::<BifConfig>::new(first.clone());
		let b = Rpc::<BifConfig>::new(second.clone());
		for agent in [&a, &b] {
			let (u, g) = tokio::io::duplex(1 << 20);
			let (ur, uw) = tokio::io::split(u);
			let (gr, gw) = tokio::io::split(g);
			user.add_direct(agent.me(), child_port(ur, uw), Rtt(0))
				.expect("fresh link");
			agent
				.add_direct(Address::User, child_port(gr, gw), Rtt(0))
				.expect("fresh link");
		}
		let (stash, mut stashed) = tokio::sync::mpsc::unbounded_channel();
		service::Server::register_endpoints(Stash(stash), &a);
		service::Server::register_endpoints(Echo, &b);

		let (x, y) = user.pipe_pair("brokered");
		service::Client::new(user.remote(first))
			.connect_tcp(x, String::new())
			.await
			.expect("stashed");
		let x = stashed.recv().await.expect("stashed");
		let to_b = service::Client::new(user.remote(second));
		let (echoing, stream) = tokio::time::timeout(Duration::from_secs(5), async {
			tokio::join!(to_b.connect_tcp(y, String::new()), x.connect())
		})
		.await
		.expect("connected");
		echoing.expect("echo");
		let (mut reader, mut writer) = tokio::io::split(stream.expect("stream"));
		let data: Vec<u8> = (0..1 << 20).map(|i: u32| (i * 7 + i / 13) as u8).collect();
		let expected = data.clone();
		let writing = tokio::spawn(async move {
			writer.write_all(&data).await.expect("write");
			writer.shutdown().await.expect("shutdown");
			writer
		});
		let mut got = Vec::new();
		tokio::time::timeout(Duration::from_secs(20), reader.read_to_end(&mut got))
			.await
			.expect("echoed")
			.expect("read");
		let _writer = writing.await.expect("writer");
		assert!(got == expected);
	}

	fn peer_dialer(rpc: &Rpc<BifConfig>, peer: Address) -> Arc<TunnelDialer> {
		let carriers = Arc::new(super::IrohCarriers::default());
		rpc.add_pipe_carrier(IROH, IROH_RANK, carriers.clone());
		let dialer = Arc::new(TunnelDialer::new(DatagramRouter::new(rpc, peer.clone())));
		carriers.add(peer, &dialer);
		dialer
	}

	#[tokio::test]
	async fn a_brokered_pipe_moves_onto_the_agents_own_link() {
		let first = Address::Agent(crate::ConnId::generate());
		let second = Address::Agent(crate::ConnId::generate());
		let user = Rpc::<BifConfig>::new(Address::User);
		let a = Rpc::<BifConfig>::new(first.clone());
		let b = Rpc::<BifConfig>::new(second.clone());
		for agent in [&a, &b] {
			let (u, g) = tokio::io::duplex(1 << 20);
			let (ur, uw) = tokio::io::split(u);
			let (gr, gw) = tokio::io::split(g);
			user.add_direct(agent.me(), child_port(ur, uw), Rtt(0))
				.expect("fresh link");
			agent
				.add_direct(Address::User, child_port(gr, gw), Rtt(0))
				.expect("fresh link");
		}
		let a_dialer = peer_dialer(&a, second.clone());
		let b_dialer = peer_dialer(&b, first.clone());
		let (_a_ep, _b_ep, a_conn, b_conn) = connected_pair().await;
		serve_iroh(&a, &a_dialer, a_conn, second.clone());
		serve_iroh(&b, &b_dialer, b_conn, first.clone());
		tokio::time::sleep(Duration::from_millis(200)).await;

		let (stash, mut stashed) = tokio::sync::mpsc::unbounded_channel();
		service::Server::register_endpoints(Stash(stash), &a);
		service::Server::register_endpoints(Echo, &b);
		let (x, y) = user.pipe_pair("brokered");
		service::Client::new(user.remote(first))
			.connect_tcp(x, String::new())
			.await
			.expect("stashed");
		let x = stashed.recv().await.expect("stashed");
		let to_b = service::Client::new(user.remote(second.clone()));
		let (echoing, stream) = tokio::time::timeout(Duration::from_secs(5), async {
			tokio::join!(to_b.connect_tcp(y, String::new()), x.connect())
		})
		.await
		.expect("connected");
		echoing.expect("echo");
		let (mut reader, mut writer) = tokio::io::split(stream.expect("stream"));
		writer.write_all(b"hello").await.expect("write");
		let mut hello = [0u8; 5];
		tokio::time::timeout(Duration::from_secs(5), reader.read_exact(&mut hello))
			.await
			.expect("echoed")
			.expect("read");
		tokio::time::sleep(Duration::from_millis(300)).await;

		user.remove_direct(second);
		b.remove_direct(Address::User);
		let data: Vec<u8> = (0..4 << 20).map(|i: u32| (i * 7 + i / 13) as u8).collect();
		let expected = data.clone();
		let writing = tokio::spawn(async move {
			writer.write_all(&data).await.expect("write");
			writer.shutdown().await.expect("shutdown");
			writer
		});
		let mut got = Vec::new();
		tokio::time::timeout(Duration::from_secs(20), reader.read_to_end(&mut got))
			.await
			.expect("echoed without the user")
			.expect("read");
		let _writer = writing.await.expect("writer");
		assert!(got == expected);
		let report = a_dialer.report();
		assert!(!report.contains(", 0 opened in total"), "{report}");
	}
}
