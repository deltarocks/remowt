use std::io;
use std::sync::Arc;

pub use bifrostlink::{Pipe, PipeAccept, PipeStream};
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
	use crate::generated::remowt::forward::{Error, service};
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
		) -> Result<Result<(), Error>, crate::Error> {
			let stream = tunnel
				.connect()
				.await
				.map_err(|e| crate::Error::Response(e.to_string()))?;
			tokio::spawn(async move {
				let (mut r, mut w) = tokio::io::split(stream);
				let _ = tokio::io::copy(&mut r, &mut w).await;
				let _ = w.shutdown().await;
			});
			Ok(Ok(()))
		}
		async fn open_udp(
			&self,
			_from: Address,
			_addr: String,
		) -> Result<Result<u64, Error>, crate::Error> {
			Ok(Err(Error::NoIroh))
		}
		async fn connect_unix(
			&self,
			_from: Address,
			_tunnel: Pipe,
			_path: String,
		) -> Result<Result<(), Error>, crate::Error> {
			Ok(Err(Error::NoIroh))
		}
	}

	fn linked() -> (Rpc<BifConfig>, Rpc<BifConfig>) {
		let user = Rpc::<BifConfig>::new(Address::User);
		let agent = Rpc::<BifConfig>::new(Address::Agent);
		let (u, a) = tokio::io::duplex(1 << 20);
		let (ur, uw) = tokio::io::split(u);
		let (ar, aw) = tokio::io::split(a);
		user.add_direct(Address::Agent, child_port(ur, uw), Rtt(0));
		agent.add_direct(Address::User, child_port(ar, aw), Rtt(0));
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
		let user_dialer = dialer(&user, Address::Agent);
		let agent_dialer = dialer(&agent, Address::User);
		service::Server::register_endpoints(Echo, &agent);
		let (_client_ep, _agent_ep, client_conn, agent_conn) = connected_pair().await;
		serve_iroh(&user, &user_dialer, client_conn, Address::Agent);
		serve_iroh(&agent, &agent_dialer, agent_conn, Address::User);
		tokio::time::sleep(Duration::from_millis(200)).await;

		let (pipe, accept) = user
			.remote(Address::Agent)
			.pipe("echo")
			.await
			.expect("offered");
		service::Client::new(user.remote(Address::Agent))
			.connect_tcp(pipe, String::new())
			.await
			.expect("rpc")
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
}
