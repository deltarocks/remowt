use anyhow::{Context as _, Result, anyhow, ensure};
use bifrostlink::hello::{self, HelloError, Link, Methods, Proof};
use bifrostlink::{Port, Rpc, Rtt};
pub use bifrostlink_noise::method::{Initiator, Responder};
pub use bifrostlink_noise::{KeyPair, PublicKey};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};

use crate::{Address, BifConfig};

const MAX_KEY_LINE: u64 = 128;

/// For transports whose other end can only be the expected program.
#[must_use]
pub fn trusted() -> Methods {
	Methods::new().trusted()
}

/// Links to the peer with this address.
pub async fn connect(
	port: Port,
	methods: &Methods,
	me: &Address,
	peer: &Address,
) -> Result<Link<Address>, HelloError> {
	let link = hello::connect(port, methods, Some(me)).await?;
	if link.peer() != peer {
		let reason = format!("it is {:?} instead of {peer:?}", link.peer());
		return Err(HelloError::Unacceptable(reason));
	}
	Ok(link)
}

/// Links to a program that was started here, over its stdin and stdout.
pub async fn reach(rpc: &Rpc<BifConfig>, port: Port, peer: &Address) -> Result<()> {
	let link = connect(port, &trusted(), &rpc.me(), peer)
		.await
		.with_context(|| format!("linking to {peer:?}"))?;
	rpc.add_link(link, Rtt(0))?;
	Ok(())
}

/// Links to the peer that asks for this address, and refuses others.
pub async fn accept(
	port: Port,
	methods: &Methods,
	me: &Address,
	peer: &Address,
) -> Result<Link<Address>, HelloError> {
	hello::accept(port, methods, me, |_: &Proof, asked| {
		asked
			.filter(|asked| asked == peer)
			.ok_or_else(|| format!("{peer:?} is expected here"))
	})
	.await
}

#[must_use]
pub fn key_to_hex(key: &PublicKey) -> String {
	hex::encode(key)
}

/// Reads the line in which an agent on `--listen` says its key.
pub async fn read_key(from: impl AsyncRead + Unpin) -> Result<PublicKey> {
	let mut line = String::new();
	BufReader::new(from.take(MAX_KEY_LINE))
		.read_line(&mut line)
		.await
		.context("reading the key of the agent")?;
	ensure!(!line.is_empty(), "the agent ended before it said its key");
	key_from_hex(&line)
}

pub fn key_from_hex(key: &str) -> Result<PublicKey> {
	let bytes = hex::decode(key.trim()).context("the key is not hex")?;
	bytes
		.try_into()
		.map_err(|bytes: Vec<u8>| anyhow!("the key is {} bytes, expected 32", bytes.len()))
}

/// Links two peers in one process.
#[doc(hidden)]
pub async fn join(a: &Rpc<BifConfig>, b: &Rpc<BifConfig>) {
	let (near, far) = tokio::io::duplex(1 << 16);
	let [near, far] = [near, far].map(|end| {
		let (reader, writer) = tokio::io::split(end);
		crate::port::child_port(reader, writer)
	});
	let (a_me, b_me) = (a.me(), b.me());
	let trusted = trusted();
	let (near, far) = tokio::join!(
		connect(near, &trusted, &a_me, &b_me),
		accept(far, &trusted, &b_me, &a_me)
	);
	a.replace_link(near.expect("linked"), Rtt(0))
		.expect("own link");
	b.replace_link(far.expect("linked"), Rtt(0))
		.expect("own link");
}

#[cfg(test)]
mod tests {
	use bifrostlink::hello::{HelloError, Methods};

	use super::{
		Initiator, KeyPair, Responder, accept, connect, key_from_hex, key_to_hex, trusted,
	};
	use crate::port::child_port;
	use crate::{Address, TEST_AGENT};

	#[tokio::test]
	async fn only_the_client_with_the_key_reaches_the_agent() {
		let (client, agent) = (KeyPair::generate(), KeyPair::generate());
		let known = key_from_hex(&key_to_hex(&client.public())).expect("a key");
		let theirs = Methods::new().method(Responder::new(agent.clone(), move |key| *key == known));
		for (key, linked) in [(client, true), (KeyPair::generate(), false)] {
			let (near, far) = tokio::io::duplex(1 << 16);
			let [near, far] = [near, far].map(|end| {
				let (reader, writer) = tokio::io::split(end);
				child_port(reader, writer)
			});
			let ours = Methods::new().method(Initiator::new(key, agent.public()));
			let (near, far) = tokio::join!(
				connect(near, &ours, &Address::User, &TEST_AGENT),
				accept(far, &theirs, &TEST_AGENT, &Address::User)
			);
			assert_eq!((near.is_ok(), far.is_ok()), (linked, linked));
		}
	}

	#[tokio::test]
	async fn another_peer_than_expected_is_refused() {
		let (near, far) = tokio::io::duplex(1 << 16);
		let [near, far] = [near, far].map(|end| {
			let (reader, writer) = tokio::io::split(end);
			child_port(reader, writer)
		});
		let trusted = trusted();
		let (near, far) = tokio::join!(
			connect(near, &trusted, &TEST_AGENT, &Address::User),
			accept(far, &trusted, &TEST_AGENT, &Address::User)
		);
		assert!(matches!(near, Err(HelloError::Refused(_))));
		assert!(matches!(far, Err(HelloError::Unacceptable(_))));
	}

	#[test]
	fn a_key_has_its_length() {
		assert!(key_from_hex("00ff").is_err());
		assert!(key_from_hex("no").is_err());
	}
}
