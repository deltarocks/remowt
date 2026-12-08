use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow};
use bifrostlink::{AddressT as _, Rpc, Rtt};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::port::child_port;
use crate::{Address, BifConfig};

pub const SOCKET_ENV: &str = "REMOWT_AGENT_SOCKET";

pub const SOCKET_NAME: &str = "agent.sock";

pub fn local_socket() -> anyhow::Result<PathBuf> {
	let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR not set")?;
	Ok(PathBuf::from(dir).join("remowt-local"))
}

pub fn socket_path() -> anyhow::Result<PathBuf> {
	match std::env::var_os(SOCKET_ENV) {
		Some(p) => Ok(PathBuf::from(p)),
		None => local_socket(),
	}
}

fn encode_peer(addr: &Address) -> Vec<u8> {
	let mut output = crate::pds::Output::new();
	addr.encode(&mut output)
		.expect("address should be encodable");
	output.into_inner()
}
fn decode_peer(bytes: &[u8]) -> anyhow::Result<Address> {
	let mut input = crate::pds::Input::new(bytes);
	let addr = Address::decode(&mut input).map_err(|e| anyhow!("bad gateway peer address: {e}"))?;
	anyhow::ensure!(
		input.remaining() == 0,
		"trailing bytes in gateway peer address"
	);
	Ok(addr)
}

pub async fn serve(rpc: Rpc<BifConfig>, path: &Path) -> anyhow::Result<()> {
	let _ = tokio::fs::remove_file(path).await;
	let listener = UnixListener::bind(path)
		.with_context(|| format!("binding agent gateway at {}", path.display()))?;
	let conn = rpc.me().conn();
	let peer = encode_peer(&rpc.me());
	let peer_len = u8::try_from(peer.len()).expect("address fits a byte length");
	tokio::spawn(async move {
		loop {
			let mut stream = match listener.accept().await {
				Ok((stream, _)) => stream,
				Err(e) => {
					warn!("gateway accept failed: {e}");
					continue;
				}
			};
			let id = Uuid::new_v4().as_u128();
			let mut hello = Vec::with_capacity(1 + peer.len() + 16);
			hello.push(peer_len);
			hello.extend_from_slice(&peer);
			hello.extend_from_slice(&id.to_be_bytes());
			if let Err(e) = stream.write_all(&hello).await {
				warn!("gateway handshake failed: {e}");
				continue;
			}
			debug!("gateway client {id:032x}");
			let (rx, tx) = stream.into_split();
			if let Err(e) = rpc.add_direct(
				Address::Ephemeral(conn, Uuid::from_u128(id)),
				child_port(rx, tx),
				Rtt(0),
			) {
				warn!("gateway client {id:032x}: {e}");
			}
		}
	});
	Ok(())
}

pub async fn connect(path: &Path) -> anyhow::Result<Rpc<BifConfig>> {
	let mut stream = UnixStream::connect(path)
		.await
		.with_context(|| format!("connecting to agent gateway at {}", path.display()))?;

	let peer_len = stream
		.read_u8()
		.await
		.context("reading gateway handshake")?;
	let mut peer = vec![0u8; usize::from(peer_len)];
	stream
		.read_exact(&mut peer)
		.await
		.context("reading gateway handshake")?;
	let peer = decode_peer(&peer)?;
	let mut id = [0u8; 16];
	stream
		.read_exact(&mut id)
		.await
		.context("reading gateway handshake")?;
	let id = u128::from_be_bytes(id);

	let (rx, tx) = stream.into_split();
	let rpc = Rpc::<BifConfig>::new(Address::Ephemeral(peer.conn(), Uuid::from_u128(id)));
	rpc.add_direct(peer, child_port(rx, tx), Rtt(0))?;
	rpc.wait_for_connection_to(Address::User)
		.await
		.map_err(|_| anyhow!("no route to the User through the agent"))?;
	Ok(rpc)
}
