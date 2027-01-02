use std::io;

use remowt_endpoints::subprocess::ExitStatus;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub const VERSION: u32 = 1;
pub const OLDEST: u32 = 1;

pub const HELLO: u8 = b'h';
pub const INPUT: u8 = b'i';
pub const RESIZE: u8 = b'r';
pub const KEEP: u8 = b'k';
pub const ASK_FOREGROUND: u8 = b'f';

pub const WELCOME: u8 = b'W';
pub const SCREEN: u8 = b'S';
pub const OUTPUT: u8 = b'O';
pub const FOREGROUND: u8 = b'F';
pub const KEPT: u8 = b'K';
pub const ENDED: u8 = b'E';

const MAX_FRAME: u32 = 64 << 20;

#[derive(Serialize, Deserialize)]
pub struct Hello {
	pub version: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
	pub at: u64,
	pub cols: u16,
	pub rows: u16,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
	pub start: u64,
	pub seen: u64,
	pub sizes: Vec<Size>,
	pub screen: Option<Size>,
}

#[derive(Serialize, Deserialize)]
pub struct Front {
	pub program: Option<String>,
	pub cwd: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum End {
	Code(i32),
	Signal(i32),
	Unknown,
}

impl From<ExitStatus> for End {
	fn from(status: ExitStatus) -> Self {
		match status {
			ExitStatus::Code(code) => Self::Code(code),
			ExitStatus::Signal(signal) => Self::Signal(signal),
			ExitStatus::Unknown => Self::Unknown,
		}
	}
}

impl From<End> for ExitStatus {
	fn from(end: End) -> Self {
		match end {
			End::Code(code) => Self::Code(code),
			End::Signal(signal) => Self::Signal(signal),
			End::Unknown => Self::Unknown,
		}
	}
}

pub async fn send(to: &mut (impl AsyncWrite + Unpin), tag: u8, parts: &[&[u8]]) -> io::Result<()> {
	let len = parts.iter().map(|part| part.len()).sum::<usize>() as u32;
	let mut head = [tag, 0, 0, 0, 0];
	head[1..].copy_from_slice(&len.to_be_bytes());
	to.write_all(&head).await?;
	for part in parts {
		to.write_all(part).await?;
	}
	Ok(())
}

pub async fn send_json(
	to: &mut (impl AsyncWrite + Unpin),
	tag: u8,
	value: &impl Serialize,
) -> io::Result<()> {
	send(to, tag, &[&serde_json::to_vec(value)?]).await
}

pub async fn receive(from: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<(u8, Vec<u8>)>> {
	let tag = match from.read_u8().await {
		Ok(tag) => tag,
		Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
		Err(e) => return Err(e),
	};
	let len = from.read_u32().await?;
	if len > MAX_FRAME {
		return Err(io::Error::other(format!("a frame of {len} bytes")));
	}
	let mut payload = vec![0; len as usize];
	from.read_exact(&mut payload).await?;
	Ok(Some((tag, payload)))
}

pub fn screen(size: Size) -> [u8; 12] {
	let mut head = [0; 12];
	head[..8].copy_from_slice(&size.at.to_be_bytes());
	head[8..10].copy_from_slice(&size.cols.to_be_bytes());
	head[10..].copy_from_slice(&size.rows.to_be_bytes());
	head
}

pub fn parsed_screen(payload: &[u8]) -> Option<(Size, &[u8])> {
	let (at, rest) = payload.split_first_chunk::<8>()?;
	let (cols, rest) = rest.split_first_chunk::<2>()?;
	let (rows, data) = rest.split_first_chunk::<2>()?;
	let size = Size {
		at: u64::from_be_bytes(*at),
		cols: u16::from_be_bytes(*cols),
		rows: u16::from_be_bytes(*rows),
	};
	Some((size, data))
}
