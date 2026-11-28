use std::io;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use rand::Rng as _;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

const ADMIT_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPTED: u8 = 1;
const REJECTED: u8 = 0;

pub type CookieHash = [u8; 32];

#[derive(Clone)]
pub struct SessionCookie([u8; 32]);

impl SessionCookie {
	pub fn generate() -> Self {
		let mut cookie = [0; 32];
		rand::rng().fill_bytes(&mut cookie);
		Self(cookie)
	}

	pub fn hash(&self) -> CookieHash {
		hash(&self.0)
	}

	pub fn hash_hex(&self) -> String {
		hex::encode(self.hash())
	}

	pub async fn present(
		&self,
		stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
	) -> io::Result<()> {
		stream.write_all(&self.0).await?;
		stream.flush().await?;
		match stream.read_u8().await? {
			ACCEPTED => Ok(()),
			_ => Err(io::Error::new(
				io::ErrorKind::PermissionDenied,
				"agent rejected the session cookie",
			)),
		}
	}
}

fn hash(cookie: &[u8; 32]) -> CookieHash {
	Sha256::digest(cookie).into()
}

pub fn parse_hash(hex: &str) -> Result<CookieHash> {
	let bytes = hex::decode(hex).context("session cookie hash is not hex")?;
	bytes.try_into().map_err(|bytes: Vec<u8>| {
		anyhow!("session cookie hash is {} bytes, expected 32", bytes.len())
	})
}

pub async fn admit(
	stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
	expected: &CookieHash,
) -> io::Result<bool> {
	let mut cookie = [0; 32];
	tokio::time::timeout(ADMIT_TIMEOUT, stream.read_exact(&mut cookie))
		.await
		.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no session cookie presented"))??;
	let admitted = hash(&cookie) == *expected;
	stream
		.write_all(&[if admitted { ACCEPTED } else { REJECTED }])
		.await?;
	stream.flush().await?;
	Ok(admitted)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn right_cookie_is_admitted() {
		let cookie = SessionCookie::generate();
		let expected = parse_hash(&cookie.hash_hex()).expect("hex round trip");
		let (mut client, mut agent) = tokio::io::duplex(64);
		let (presented, admitted) =
			tokio::join!(cookie.present(&mut client), admit(&mut agent, &expected));
		presented.expect("accepted");
		assert!(admitted.expect("handshake"));
	}

	#[tokio::test]
	async fn wrong_cookie_is_rejected() {
		let expected = SessionCookie::generate().hash();
		let (mut client, mut agent) = tokio::io::duplex(64);
		let intruder = SessionCookie::generate();
		let (presented, admitted) =
			tokio::join!(intruder.present(&mut client), admit(&mut agent, &expected));
		assert_eq!(
			presented.expect_err("rejected").kind(),
			io::ErrorKind::PermissionDenied
		);
		assert!(!admitted.expect("handshake"));
	}

	#[test]
	fn short_hash_is_refused() {
		assert!(parse_hash("abcd").is_err());
		assert!(parse_hash("zz").is_err());
	}
}
