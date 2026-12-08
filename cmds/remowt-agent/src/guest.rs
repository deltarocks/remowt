use std::fs::{File, OpenOptions};
use std::future::Future as _;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use bifrostlink::Rpc;
use nix::fcntl::OFlag;
use remowt_link_shared::BifConfig;
use remowt_link_shared::session::{Medium, serve_agent};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;
use tokio_vsock::{VMADDR_CID_ANY, VMADDR_CID_HOST, VsockAddr, VsockListener};
use tracing::{debug, warn};

use crate::LinkEnded;

pub fn serial_path(name: &str) -> Result<PathBuf> {
	if name.contains('/') {
		return Ok(PathBuf::from(name));
	}
	let named = Path::new("/dev/virtio-ports").join(name);
	if named.exists() {
		return Ok(named);
	}
	for entry in
		std::fs::read_dir("/sys/class/virtio-ports").context("listing /sys/class/virtio-ports")?
	{
		let entry = entry?;
		let port_name = std::fs::read_to_string(entry.path().join("name")).unwrap_or_default();
		if port_name.trim_end() == name {
			return Ok(Path::new("/dev").join(entry.file_name()));
		}
	}
	Err(anyhow!("no virtio-serial port named {name}"))
}

const HANGUP_RETRY: Duration = Duration::from_millis(200);

struct Side {
	fd: Option<AsyncFd<File>>,
}

impl Side {
	fn new(file: File) -> io::Result<Self> {
		let fd = unsafe { AsyncFd::register(file) }.map_err(|e| io::Error::other(e.to_string()))?;
		Ok(Self { fd: Some(fd) })
	}

	fn fd(&self) -> &AsyncFd<File> {
		self.fd.as_ref().expect("registered")
	}

	fn reregister(&mut self) -> io::Result<()> {
		let file = self.fd.take().expect("registered").into_inner();
		*self = Self::new(file)?;
		Ok(())
	}
}

pub struct SerialReader(Side);

pub struct SerialWriter {
	side: Side,
	retry: Option<Pin<Box<Sleep>>>,
}

pub fn open_serial(path: &Path) -> Result<(SerialReader, SerialWriter)> {
	let file = OpenOptions::new()
		.read(true)
		.write(true)
		.custom_flags(OFlag::O_NONBLOCK.bits())
		.open(path)
		.with_context(|| format!("opening {}", path.display()))?;
	let writer = file.try_clone()?;
	Ok((
		SerialReader(Side::new(file)?),
		SerialWriter {
			side: Side::new(writer)?,
			retry: None,
		},
	))
}

impl AsyncRead for SerialReader {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		loop {
			let mut guard = ready!(self.0.fd().poll_read_ready(cx))?;
			let hung_up = guard.ready().is_read_closed();
			let unfilled = buf.initialize_unfilled();
			match guard.try_io(|inner| inner.get_ref().read(unfilled)) {
				Ok(Ok(n)) => {
					buf.advance(n);
					return Poll::Ready(Ok(()));
				}
				Ok(Err(e)) => return Poll::Ready(Err(e)),
				Err(_would_block) => {
					if hung_up {
						self.0.reregister()?;
					}
				}
			}
		}
	}
}

impl AsyncWrite for SerialWriter {
	fn poll_write(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		data: &[u8],
	) -> Poll<io::Result<usize>> {
		loop {
			if let Some(retry) = &mut self.retry {
				ready!(retry.as_mut().poll(cx));
				self.retry = None;
			}
			let mut guard = ready!(self.side.fd().poll_write_ready(cx))?;
			let hung_up = guard.ready().is_write_closed();
			match guard.try_io(|inner| inner.get_ref().write(data)) {
				Ok(result) => return Poll::Ready(result),
				Err(_would_block) => {
					if hung_up {
						self.side.reregister()?;
						self.retry = Some(Box::pin(tokio::time::sleep(HANGUP_RETRY)));
					}
				}
			}
		}
	}

	fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}
}

pub async fn serve_serial(rpc: &Rpc<BifConfig>, name: &str, on_end: LinkEnded) -> Result<()> {
	let path = serial_path(name)?;
	debug!("serving the link on {}", path.display());
	let (reader, writer) = open_serial(&path)?;
	serve_agent(rpc, reader, writer, Medium::Serial, &*on_end).await?;
	Ok(())
}

pub async fn serve_vsock(rpc: &Rpc<BifConfig>, port: u32, on_end: LinkEnded) -> Result<()> {
	let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, port))
		.with_context(|| format!("listening on vsock port {port}"))?;
	debug!("serving the link on vsock port {port}");
	let mut current: Option<tokio::task::JoinHandle<()>> = None;
	loop {
		let (stream, peer) = listener.accept().await?;
		if peer.cid() != VMADDR_CID_HOST {
			warn!("refused a vsock connection from cid {}", peer.cid());
			continue;
		}
		if let Some(previous) = current.take() {
			debug!("host reconnected, replacing the previous session");
			previous.abort();
			on_end();
		}
		let rpc = rpc.clone();
		let on_end = on_end.clone();
		current = Some(tokio::spawn(async move {
			let (reader, writer) = tokio::io::split(stream);
			if let Err(e) = serve_agent(&rpc, reader, writer, Medium::Connection, &*on_end).await {
				warn!("vsock session failed: {e}");
			}
		}));
	}
}
