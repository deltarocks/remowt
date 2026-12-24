use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::time::Duration;

use remowt_ui_prompt::{Prompter, Source};
use tokio::io::{
	AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite,
	AsyncWriteExt as _, BufReader,
};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{info, warn};

use super::keys::Key;

const MAX_LINE: u64 = 1002;
const REMEMBER: Duration = Duration::from_secs(5 * 60);

const OK: &[u8] = b"OK\n";
const FORBIDDEN: &[u8] = b"ERR 67109115 Forbidden <GPG Agent>\n";
const CANCELLED: &[u8] = b"ERR 83886179 Operation cancelled <Pinentry>\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Operation {
	Sign,
	Decrypt,
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
	Ignore,
	Forward,
	Reset,
	Describe,
	SelectKey(String),
	Use(Operation),
	Refuse,
}

fn is_hex(s: &str) -> bool {
	!s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_keygrip(s: &str) -> bool {
	s.len() == 40 && is_hex(s)
}

fn parse(line: &[u8]) -> Request {
	let Ok(line) = std::str::from_utf8(line) else {
		return Request::Refuse;
	};
	let line = line.trim_end_matches(['\r', '\n']);
	if line.is_empty() || line.starts_with('#') {
		return Request::Ignore;
	}
	let mut words = line.split(' ').filter(|w| !w.is_empty());
	let command = words.next().unwrap_or_default().to_ascii_uppercase();
	let args: Vec<&str> = words.collect();
	match (command.as_str(), args.as_slice()) {
		("RESET", []) => Request::Reset,
		("NOP" | "BYE", []) => Request::Forward,
		("OPTION", [option]) if option.starts_with("agent-awareness=") => Request::Forward,
		("GETINFO", ["version" | "restricted"]) => Request::Forward,
		("SCD", ["SERIALNO"] | ["GETINFO", "version"]) => Request::Forward,
		("HAVEKEY", grips) if !grips.is_empty() && grips.iter().all(|g| is_keygrip(g)) => {
			Request::Forward
		}
		("KEYINFO", [grip]) if is_keygrip(grip) => Request::Forward,
		("SETKEY" | "SIGKEY", [grip]) if is_keygrip(grip) => {
			Request::SelectKey(grip.to_ascii_uppercase())
		}
		("SETKEYDESC", _) => Request::Describe,
		("SETHASH", [algorithm, hash])
			if algorithm.bytes().all(|b| b.is_ascii_digit()) && is_hex(hash) =>
		{
			Request::Forward
		}
		("PKSIGN", []) => Request::Use(Operation::Sign),
		("PKSIGN", ["--", nonce]) if is_hex(nonce) => Request::Use(Operation::Sign),
		("PKDECRYPT", []) => Request::Use(Operation::Decrypt),
		_ => Request::Refuse,
	}
}

fn escape_markup(s: &str) -> String {
	s.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
}

fn describe_key(key: &Key) -> String {
	let text = format!(
		"Remote gpg asks to use the key\n\"{}\"\n{}",
		key.uid, key.fingerprint
	);
	let mut out = "SETKEYDESC ".to_owned();
	for b in text.bytes() {
		match b {
			b' ' => out.push('+'),
			b if b.is_ascii_alphanumeric() => out.push(b as char),
			b => out.push_str(&format!("%{b:02X}")),
		}
	}
	out.push('\n');
	out
}

pub(super) struct Access<P> {
	prompter: P,
	keys: HashMap<String, Key>,
	granted: Mutex<HashMap<(String, Operation), Option<Instant>>>,
}

impl<P: Prompter> Access<P> {
	pub(super) fn new(prompter: P, keys: HashMap<String, Key>) -> Self {
		Self {
			prompter,
			keys,
			granted: Mutex::new(HashMap::new()),
		}
	}

	async fn confirm(&self, grip: &str, key: &Key, operation: Operation) -> bool {
		let mut granted = self.granted.lock().await;
		let id = (grip.to_owned(), operation);
		match granted.get(&id) {
			Some(None) => return true,
			Some(Some(until)) if Instant::now() < *until => return true,
			_ => {}
		}
		let (prompt, action) = match operation {
			Operation::Sign => ("Sign", "sign"),
			Operation::Decrypt => ("Decrypt", "decrypt"),
		};
		let answer = self
			.prompter
			.prompt_enum(
				prompt,
				&format!(
					"Allow the remote to {action} with your gpg key?\n\n<b>Key:</b> {}\n<b>Fingerprint:</b> {}",
					escape_markup(&key.uid),
					key.fingerprint
				),
				&["No", "Yes", "Yes for 5 minutes", "Yes until disconnect"],
				&[Source(Cow::Borrowed("gpg"))],
			)
			.await;
		let allowed = match answer {
			Ok(1) => true,
			Ok(2) => {
				granted.insert(id, Some(Instant::now() + REMEMBER));
				true
			}
			Ok(3) => {
				granted.insert(id, None);
				true
			}
			Ok(_) => false,
			Err(e) => {
				warn!("gpg confirmation failed: {e}");
				false
			}
		};
		info!(
			?operation,
			fingerprint = key.fingerprint,
			allowed,
			"gpg key request"
		);
		allowed
	}

	pub(super) async fn serve(
		&self,
		client: impl AsyncRead + AsyncWrite,
		agent: impl AsyncRead + AsyncWrite,
	) -> io::Result<()> {
		let (from_client, to_client) = tokio::io::split(client);
		let (from_agent, to_agent) = tokio::io::split(agent);
		let mut session = Session {
			from_client: BufReader::new(from_client),
			to_client,
			from_agent: BufReader::new(from_agent),
			to_agent,
		};
		let greeting = session.agent_line().await?;
		send(&mut session.to_client, &greeting).await?;

		let mut selected: Option<String> = None;
		while let Some(line) = read_line(&mut session.from_client).await? {
			match parse(&line) {
				Request::Ignore => {}
				Request::Forward => {
					session.exchange(&line, false).await?;
				}
				Request::Reset => {
					selected = None;
					session.exchange(&line, false).await?;
				}
				Request::Describe => send(&mut session.to_client, OK).await?,
				Request::SelectKey(grip) => {
					let accepted = session.exchange(&line, false).await?;
					selected = accepted.then_some(grip);
				}
				Request::Refuse => send(&mut session.to_client, FORBIDDEN).await?,
				Request::Use(operation) => {
					let Some((grip, key)) =
						selected.as_ref().and_then(|g| self.keys.get_key_value(g))
					else {
						send(&mut session.to_client, FORBIDDEN).await?;
						continue;
					};
					let allowed = tokio::select! {
						allowed = self.confirm(grip, key, operation) => allowed,
						e = interrupted(&mut session.from_client) => return Err(e),
					};
					if !allowed {
						send(&mut session.to_client, CANCELLED).await?;
						continue;
					}
					session.describe(key).await?;
					session
						.exchange(&line, operation == Operation::Decrypt)
						.await?;
				}
			}
		}
		Ok(())
	}
}

struct Session<CR, CW, AR, AW> {
	from_client: CR,
	to_client: CW,
	from_agent: AR,
	to_agent: AW,
}

impl<CR, CW, AR, AW> Session<CR, CW, AR, AW>
where
	CR: AsyncBufRead + Unpin,
	CW: AsyncWrite + Unpin,
	AR: AsyncBufRead + Unpin,
	AW: AsyncWrite + Unpin,
{
	async fn agent_line(&mut self) -> io::Result<Vec<u8>> {
		tokio::select! {
			line = read_line(&mut self.from_agent) => {
				line?.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
			}
			e = interrupted(&mut self.from_client) => Err(e),
		}
	}

	async fn describe(&mut self, key: &Key) -> io::Result<()> {
		send(&mut self.to_agent, describe_key(key).as_bytes()).await?;
		let answer = self.agent_line().await?;
		if keyword(&answer) != b"OK" {
			return Err(io::Error::other("gpg-agent refused the key description"));
		}
		Ok(())
	}

	async fn exchange(&mut self, request: &[u8], ciphertext: bool) -> io::Result<bool> {
		send(&mut self.to_agent, request).await?;
		loop {
			let line = self.agent_line().await?;
			match keyword(&line) {
				b"OK" => {
					send(&mut self.to_client, &line).await?;
					return Ok(true);
				}
				b"ERR" => {
					send(&mut self.to_client, &line).await?;
					return Ok(false);
				}
				b"INQUIRE" if line.starts_with(b"INQUIRE PINENTRY_LAUNCHED") => {
					send(&mut self.to_agent, b"END\n").await?;
				}
				b"INQUIRE" if ciphertext && line.trim_ascii_end() == b"INQUIRE CIPHERTEXT" => {
					send(&mut self.to_client, &line).await?;
					self.relay_data().await?;
				}
				b"INQUIRE" => send(&mut self.to_agent, b"CAN\n").await?,
				_ => send(&mut self.to_client, &line).await?,
			}
		}
	}

	async fn relay_data(&mut self) -> io::Result<()> {
		loop {
			let line = read_line(&mut self.from_client)
				.await?
				.ok_or(io::ErrorKind::UnexpectedEof)?;
			let word = keyword(&line);
			if !matches!(word, b"D" | b"END" | b"CAN") {
				return Err(io::Error::new(
					io::ErrorKind::InvalidData,
					"unexpected command inside an inquiry",
				));
			}
			send(&mut self.to_agent, &line).await?;
			if word != b"D" {
				return Ok(());
			}
		}
	}
}

fn keyword(line: &[u8]) -> &[u8] {
	line.split(|b| b.is_ascii_whitespace())
		.next()
		.unwrap_or_default()
}

async fn interrupted(client: &mut (impl AsyncBufRead + Unpin)) -> io::Error {
	match client.fill_buf().await {
		Ok([]) => io::ErrorKind::UnexpectedEof.into(),
		Ok(_) => io::Error::new(
			io::ErrorKind::InvalidData,
			"the client sent a command before the previous one was answered",
		),
		Err(e) => e,
	}
}

async fn send(to: &mut (impl AsyncWrite + Unpin), line: &[u8]) -> io::Result<()> {
	to.write_all(line).await?;
	to.flush().await
}

async fn read_line(from: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<Vec<u8>>> {
	let mut line = Vec::new();
	from.take(MAX_LINE).read_until(b'\n', &mut line).await?;
	if line.is_empty() {
		return Ok(None);
	}
	if line.last() != Some(&b'\n') {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"truncated or oversized line",
		));
	}
	Ok(Some(line))
}

#[cfg(test)]
mod tests {
	use super::{Operation, Request, parse};

	const GRIP: &str = "E50D9FDA14594CAA9D05C3279BE6CBEA38168FAE";

	#[test]
	fn what_gpg_needs_is_recognised() {
		for line in [
			"GETINFO version",
			"OPTION agent-awareness=2.1.0",
			"SCD SERIALNO",
			"SETHASH 10 C919",
			&format!("HAVEKEY {GRIP} {GRIP}"),
			&format!("KEYINFO {GRIP}"),
		] {
			assert_eq!(
				parse(format!("{line}\n").as_bytes()),
				Request::Forward,
				"{line}"
			);
		}
		assert_eq!(
			parse(format!("sigkey {GRIP}\n").as_bytes()),
			Request::SelectKey(GRIP.to_owned())
		);
		assert_eq!(parse(b"PKSIGN\n"), Request::Use(Operation::Sign));
		assert_eq!(parse(b"pksign -- 00ff\n"), Request::Use(Operation::Sign));
		assert_eq!(parse(b"PKDECRYPT\n"), Request::Use(Operation::Decrypt));
	}

	#[test]
	fn everything_else_is_refused() {
		for line in [
			"EXPORT_KEY E50D9FDA14594CAA9D05C3279BE6CBEA38168FAE",
			"DELETE_KEY E50D9FDA14594CAA9D05C3279BE6CBEA38168FAE",
			"GENKEY",
			"PRESET_PASSPHRASE x -1 00",
			"KILLAGENT",
			"OPTION pinentry-mode=loopback",
			"OPTION putenv=DISPLAY=:1",
			"PKSIGN --hash=sha256",
			"PKDECRYPT --kem",
			"SETHASH --inquire",
			"SCD APDU 00",
			"SCD PKSIGN OPENPGP.1",
			"SIGKEY 00",
			"\tPKSIGN",
			"PKSIGN\tx",
			"D 00",
			"END",
		] {
			assert_eq!(
				parse(format!("{line}\n").as_bytes()),
				Request::Refuse,
				"{line}"
			);
		}
	}
}
