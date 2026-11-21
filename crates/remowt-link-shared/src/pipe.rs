use std::io;
use std::sync::Arc;

pub use bifrostlink::{Pipe, PipeAccept, PipeOffer, PipeProvider, PipeStream};
use futures::future::BoxFuture;
use tokio::net::UnixStream;
use tracing::debug;

use crate::iroh_tunnel::TunnelDialer;
use crate::{Address, BifConfig};

pub const IROH: &str = "iroh";
pub const UNIX: &str = "unix";

pub struct UnixConnector;

impl PipeProvider<BifConfig> for UnixConnector {
	fn connect<'a>(
		&'a self,
		_from: &'a Address,
		ticket: &'a [u8],
		hint: &'a str,
	) -> BoxFuture<'a, io::Result<PipeStream>> {
		Box::pin(async move {
			let path = std::str::from_utf8(ticket)
				.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "unix pipe path is not utf-8"))?;
			debug!(path, hint, "pipe over forwarded unix socket");
			Ok(PipeStream::new(UnixStream::connect(path).await?))
		})
	}
}

pub struct IrohConnector(pub Arc<TunnelDialer>);

impl PipeProvider<BifConfig> for IrohConnector {
	fn connect<'a>(
		&'a self,
		_from: &'a Address,
		ticket: &'a [u8],
		hint: &'a str,
	) -> BoxFuture<'a, io::Result<PipeStream>> {
		Box::pin(async move {
			let token = <[u8; 8]>::try_from(ticket)
				.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "iroh pipe token is not 8 bytes"))?;
			let stream = self.0.open_iroh(u64::from_be_bytes(token), hint).await?;
			Ok(PipeStream::new(stream))
		})
	}
}
