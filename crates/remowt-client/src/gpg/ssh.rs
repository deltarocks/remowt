use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use russh::keys::ssh_key::sha2::{Digest as _, Sha256, Sha384, Sha512};
use russh::keys::{Algorithm, EcdsaCurve, HashAlg, PublicKey};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tracing::info;

const SSH_SOCKET: &str = "S.gpg-agent.ssh";
const SOCKET: &str = "S.gpg-agent";
const MAX_CHUNK: usize = 300;

/// What gpg-agent puts before the data of an Ed25519 key when ssh asks for a signature. scdaemon
/// strips it again.
const SHA1_PREFIX: [u8; 15] = [
	0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04, 0x14,
];

const BAD_PASSPHRASE: u32 = 11;
const BAD_PIN: u32 = 87;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LockedKey {
	grip: String,
	pub(crate) on_card: bool,
}

pub(crate) enum Signed {
	Signature(Vec<u8>),
	WrongPassphrase,
}

pub(crate) struct GpgAgent {
	stream: BufReader<UnixStream>,
}

enum Reply {
	Ok,
	Err { code: u32, message: String },
	Data(Vec<u8>),
	Inquire(String),
	Status(String),
}

impl GpgAgent {
	/// The gpg-agent that serves ssh at the socket, if it is one.
	pub(crate) async fn behind(ssh_socket: &Path) -> Result<Option<Self>> {
		if ssh_socket.file_name().is_none_or(|name| name != SSH_SOCKET) {
			return Ok(None);
		}
		let stream = UnixStream::connect(ssh_socket.with_file_name(SOCKET)).await?;
		let mut agent = Self {
			stream: BufReader::new(stream),
		};
		agent.finish().await?;
		Ok(Some(agent))
	}

	/// The keys that gpg-agent would open a window for, by their ssh fingerprint.
	pub(crate) async fn locked_keys(&mut self) -> Result<HashMap<String, LockedKey>> {
		let confirmed: Vec<String> = self
			.key_info("--ssh-list")
			.await?
			.into_iter()
			.filter(|info| info.get(8).is_some_and(|flags| flags.contains('c')))
			.map(|mut info| info.swap_remove(0))
			.collect();
		let keys = self.key_info("--list").await?;
		Ok(keys
			.into_iter()
			.filter_map(|info| {
				let [grip, kind, _, _, _, protection, fingerprint, ..] = info.as_slice() else {
					return None;
				};
				let on_card = kind == "T";
				if !on_card && protection != "P" || confirmed.contains(grip) {
					return None;
				}
				let key = LockedKey {
					grip: grip.clone(),
					on_card,
				};
				Some((fingerprint.clone(), key))
			})
			.collect())
	}

	async fn key_info(&mut self, which: &str) -> Result<Vec<Vec<String>>> {
		self.send(&format!("KEYINFO {which} --ssh-fpr")).await?;
		let mut keys = Vec::new();
		loop {
			match self.reply().await? {
				Reply::Ok => return Ok(keys),
				Reply::Status(status) => {
					if let Some(info) = status.strip_prefix("KEYINFO ") {
						keys.push(info.split(' ').map(str::to_owned).collect());
					}
				}
				Reply::Err { message, .. } => bail!("gpg-agent doesn't list its keys: {message}"),
				Reply::Data(_) | Reply::Inquire(_) => {}
			}
		}
	}

	/// The signature as ssh has it. gpg-agent calls `ask` only when it doesn't have the passphrase.
	pub(crate) async fn sign<A: Future<Output = Result<String>>>(
		&mut self,
		key: &LockedKey,
		public: &PublicKey,
		rsa_hash: Option<HashAlg>,
		data: &[u8],
		ask: impl FnMut() -> A,
	) -> Result<Signed> {
		self.command("OPTION pinentry-mode=loopback").await?;
		if key.on_card && public.algorithm() == Algorithm::Ed25519 {
			return self.sign_on_card(key, data, ask).await;
		}
		let hash = match (public.algorithm(), rsa_hash) {
			(Algorithm::Ed25519, _) => None,
			(Algorithm::Rsa { .. }, Some(HashAlg::Sha256)) => Some(("sha256", sha256(data))),
			(Algorithm::Rsa { .. }, Some(HashAlg::Sha512)) => Some(("sha512", sha512(data))),
			(Algorithm::Ecdsa { curve }, _) => Some(match curve {
				EcdsaCurve::NistP256 => ("sha256", sha256(data)),
				EcdsaCurve::NistP384 => ("sha384", hex(&Sha384::digest(data))),
				EcdsaCurve::NistP521 => ("sha512", sha512(data)),
			}),
			(other, _) => bail!("{other} is not signed through gpg-agent"),
		};
		self.command(&format!("SIGKEY {}", key.grip)).await?;
		match hash {
			Some((name, hash)) => {
				self.command(&format!("SETHASH --hash={name} {hash}"))
					.await?;
			}
			None => {
				self.send("SETHASH --inquire").await?;
				loop {
					match self.reply().await? {
						Reply::Ok => break,
						Reply::Err { message, .. } => bail!("gpg-agent: {message}"),
						Reply::Inquire(_) => self.answer(data).await?,
						Reply::Data(_) | Reply::Status(_) => {}
					}
				}
			}
		}

		self.send("PKSIGN").await?;
		let Some(signature) = self.signature(ask).await? else {
			return Ok(Signed::WrongPassphrase);
		};
		ssh_signature(public, rsa_hash, &signature)
			.map(Signed::Signature)
			.context("reading the signature of gpg-agent")
	}

	/// PKSIGN of gpg-agent refuses Ed25519 keys on cards. This is what gpg-agent does itself when
	/// ssh asks. <https://github.com/gpg/gnupg/blob/gnupg-2.4.9/agent/call-scd.c#L500>
	async fn sign_on_card<A: Future<Output = Result<String>>>(
		&mut self,
		key: &LockedKey,
		data: &[u8],
		ask: impl FnMut() -> A,
	) -> Result<Signed> {
		let data = [&SHA1_PREFIX, data].concat();
		for (index, chunk) in data.chunks(MAX_CHUNK).enumerate() {
			let append = if index == 0 { "" } else { "--append " };
			self.command(&format!("SCD SETDATA {append}{}", hex(chunk)))
				.await?;
		}
		self.send(&format!("SCD PKAUTH {}", key.grip)).await?;
		let Some(signature) = self.signature(ask).await? else {
			return Ok(Signed::WrongPassphrase);
		};
		ensure!(
			signature.len() == 64,
			"a signature of {} bytes from the card",
			signature.len()
		);
		let mut out = Vec::new();
		put(&mut out, Algorithm::Ed25519.as_str().as_bytes())?;
		put(&mut out, &signature)?;
		Ok(Signed::Signature(out))
	}

	/// How many wrong PINs the card still takes, for cards that say so.
	pub(crate) async fn pin_tries(&mut self, key: &LockedKey) -> Result<Option<u32>> {
		self.send(&format!("SCD GETATTR CHV-STATUS {}", key.grip))
			.await?;
		let mut tries = None;
		loop {
			match self.reply().await? {
				Reply::Ok => return Ok(tries),
				Reply::Status(status) => {
					if let Some(status) = status.strip_prefix("CHV-STATUS ") {
						let field = status.split(['+', ' ']).filter(|f| !f.is_empty()).nth(4);
						tries = field.and_then(|f| f.parse().ok());
					}
				}
				Reply::Err { .. } => return Ok(None),
				Reply::Data(_) | Reply::Inquire(_) => {}
			}
		}
	}

	async fn signature<A: Future<Output = Result<String>>>(
		&mut self,
		mut ask: impl FnMut() -> A,
	) -> Result<Option<Vec<u8>>> {
		let mut signature = Vec::new();
		loop {
			match self.reply().await? {
				Reply::Ok => return Ok(Some(signature)),
				Reply::Data(data) => signature.extend(data),
				Reply::Inquire(what) => match what.as_str() {
					"PASSPHRASE" => {
						let passphrase = ask().await?;
						self.answer(passphrase.as_bytes()).await?;
					}
					"CONFIRM 0" => {
						info!("the smart card waits for its button or the pinpad of its reader");
						self.answer(&[]).await?;
					}
					_ => self.send("CAN").await?,
				},
				Reply::Status(_) => {}
				Reply::Err { code, .. } if [BAD_PASSPHRASE, BAD_PIN].contains(&code) => {
					return Ok(None);
				}
				Reply::Err { message, .. } => bail!("gpg-agent: {message}"),
			}
		}
	}

	async fn command(&mut self, line: &str) -> Result<()> {
		self.send(line).await?;
		self.finish().await
	}

	async fn finish(&mut self) -> Result<()> {
		loop {
			match self.reply().await? {
				Reply::Ok => return Ok(()),
				Reply::Err { message, .. } => bail!("gpg-agent: {message}"),
				Reply::Data(_) | Reply::Inquire(_) | Reply::Status(_) => {}
			}
		}
	}

	async fn send(&mut self, line: &str) -> Result<()> {
		self.stream
			.write_all(format!("{line}\n").as_bytes())
			.await?;
		Ok(())
	}

	async fn answer(&mut self, data: &[u8]) -> Result<()> {
		let mut out = Vec::new();
		for chunk in data.chunks(MAX_CHUNK) {
			out.extend_from_slice(b"D ");
			for byte in chunk {
				match byte {
					b'%' | b'\r' | b'\n' | b'\\' => {
						out.extend_from_slice(format!("%{byte:02X}").as_bytes());
					}
					_ => out.push(*byte),
				}
			}
			out.push(b'\n');
		}
		out.extend_from_slice(b"END\n");
		self.stream.write_all(&out).await?;
		Ok(())
	}

	async fn reply(&mut self) -> Result<Reply> {
		loop {
			let mut line = Vec::new();
			self.stream.read_until(b'\n', &mut line).await?;
			ensure!(line.pop() == Some(b'\n'), "gpg-agent closed the connection");
			if let Some(data) = line.strip_prefix(b"D ") {
				return Ok(Reply::Data(unescape(data)?));
			}
			let line = String::from_utf8_lossy(&line);
			let (word, rest) = line.split_once(' ').unwrap_or((&line, ""));
			return Ok(match word {
				"OK" => Reply::Ok,
				"ERR" => {
					let (code, message) = rest.split_once(' ').unwrap_or((rest, ""));
					Reply::Err {
						code: code.parse::<u32>()? & 0xffff,
						message: message.to_owned(),
					}
				}
				"S" => Reply::Status(rest.to_owned()),
				"INQUIRE" => Reply::Inquire(rest.to_owned()),
				_ => continue,
			});
		}
	}
}

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|b| format!("{b:02X}")).collect()
}

fn sha256(data: &[u8]) -> String {
	hex(&Sha256::digest(data))
}

fn sha512(data: &[u8]) -> String {
	hex(&Sha512::digest(data))
}

fn unescape(line: &[u8]) -> Result<Vec<u8>> {
	let mut out = Vec::new();
	let mut rest = line;
	while let Some((byte, after)) = rest.split_first() {
		if *byte != b'%' {
			out.push(*byte);
			rest = after;
			continue;
		}
		let (digits, after) = after.split_at_checked(2).context("cut escape")?;
		out.push(u8::from_str_radix(std::str::from_utf8(digits)?, 16)?);
		rest = after;
	}
	Ok(out)
}

fn atoms(mut expression: &[u8]) -> Result<Vec<&[u8]>> {
	let mut out = Vec::new();
	while let Some((byte, after)) = expression.split_first() {
		if matches!(byte, b'(' | b')' | 0) {
			expression = after;
			continue;
		}
		let colon = expression.iter().position(|b| *b == b':');
		let (length, after) = expression.split_at(colon.context("no length")?);
		let length: usize = std::str::from_utf8(length)?.parse()?;
		let (atom, after) = after[1..].split_at_checked(length).context("cut value")?;
		out.push(atom);
		expression = after;
	}
	Ok(out)
}

fn put(out: &mut Vec<u8>, value: &[u8]) -> Result<()> {
	out.extend_from_slice(&u32::try_from(value.len())?.to_be_bytes());
	out.extend_from_slice(value);
	Ok(())
}

fn put_padded(out: &mut Vec<u8>, value: &[u8], length: usize) -> Result<()> {
	let missing = length.checked_sub(value.len());
	let missing = missing.with_context(|| format!("a part of {} bytes", value.len()))?;
	out.resize(out.len() + missing, 0);
	out.extend_from_slice(value);
	Ok(())
}

fn number(value: &[u8]) -> &[u8] {
	let zeros = value.iter().take_while(|b| **b == 0).count();
	&value[zeros..]
}

fn put_number(out: &mut Vec<u8>, value: &[u8]) -> Result<()> {
	let value = number(value);
	if value.first().is_some_and(|b| *b >= 0x80) {
		return put(out, &[&[0], value].concat());
	}
	put(out, value)
}

fn ssh_signature(
	public: &PublicKey,
	rsa_hash: Option<HashAlg>,
	expression: &[u8],
) -> Result<Vec<u8>> {
	let atoms = atoms(expression)?;
	let value = |name: &[u8]| {
		let mut pairs = atoms.get(2..).unwrap_or_default().chunks(2);
		pairs
			.find(|pair| pair[0] == name)
			.and_then(|pair| pair.get(1).copied())
			.ok_or_else(|| anyhow!("no {}", String::from_utf8_lossy(name)))
	};
	let mut blob = Vec::new();
	let algorithm = match public.algorithm() {
		Algorithm::Ed25519 => {
			for part in [value(b"r")?, value(b"s")?] {
				put_padded(&mut blob, part, 32)?;
			}
			Algorithm::Ed25519
		}
		Algorithm::Rsa { .. } => {
			let modulus = public
				.key_data()
				.rsa()
				.context("not an RSA key")?
				.n()
				.as_bytes();
			put_padded(&mut blob, number(value(b"s")?), number(modulus).len())?;
			Algorithm::Rsa { hash: rsa_hash }
		}
		other => {
			put_number(&mut blob, value(b"r")?)?;
			put_number(&mut blob, value(b"s")?)?;
			other
		}
	};
	let mut out = Vec::new();
	put(&mut out, algorithm.as_str().as_bytes())?;
	put(&mut out, &blob)?;
	Ok(out)
}

#[cfg(test)]
mod tests {
	use russh::keys::{HashAlg, parse_public_key_base64};

	use super::ssh_signature;

	const RSA_1024: &str = "AAAAB3NzaC1yc2EAAAADAQABAAAAgQDWVAmxbEjprJgPq7Uw/vpwGD8LqXe8UIf26AQ+IHa5+c4j2Dl0G0s8RTN8CjF8DSFIB8HRkv2DkzMmHtqUEsG1NE5yNvceqghT9lsYRImK1Iw/sX02go0pr7QE5yyC+arhox8bl4EbIwTqGug329aYYl1U8xPMwKfPEUdzCC9yUQ==";

	#[test]
	fn a_signature_that_starts_with_zero_keeps_its_length() {
		let public = parse_public_key_base64(RSA_1024).expect("a key");
		let mut expression = b"(7:sig-val(3:rsa(1:s127:".to_vec();
		expression.extend([7; 127]);
		expression.extend(b")))");

		let signature = ssh_signature(&public, Some(HashAlg::Sha256), &expression).expect("read");

		let blob = &signature[4 + "rsa-sha2-256".len()..];
		assert_eq!(blob[..4], 128_u32.to_be_bytes());
		assert_eq!(blob[4], 0);
		assert_eq!(blob[5..], [7; 127]);
	}
}
