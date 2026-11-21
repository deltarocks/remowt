use std::io;
use std::sync::Weak;
use std::sync::atomic::Ordering;

use futures::future::BoxFuture;
use remowt_link_shared::pipe::{PipeOffer, PipeProvider, PipeStream};
use remowt_link_shared::{Address, BifConfig};
use tokio::sync::oneshot;
use tracing::debug;

use crate::{Remowt, RemowtInner};

pub(crate) struct IrohOffer(pub(crate) Weak<RemowtInner>);

impl PipeProvider<BifConfig> for IrohOffer {
	fn offer<'a>(
		&'a self,
		to: &'a Address,
		hint: &'a str,
	) -> BoxFuture<'a, io::Result<Option<PipeOffer>>> {
		Box::pin(async move {
			if *to != Address::Agent {
				return Ok(None);
			}
			let Some(inner) = self.0.upgrade() else {
				return Ok(None);
			};
			if inner.iroh.live_conn().is_none() {
				return Ok(None);
			}
			let token = inner.iroh.next_token.fetch_add(1, Ordering::Relaxed);
			let (tx, rx) = oneshot::channel();
			{
				let mut subs = inner.iroh.subs.lock().expect("lock");
				subs.retain(|_, (_, tx)| !tx.is_closed());
				subs.insert(token, (hint.to_owned(), tx));
			}
			debug!(hint, token, "fast tunnel over iroh");
			let waiting = inner.iroh.ledger.wait(hint);
			Ok(Some(PipeOffer {
				ticket: token.to_be_bytes().to_vec(),
				accept: Box::pin(async move {
					let stream = rx
						.await
						.map_err(|_| io::Error::other("agent never opened the iroh tunnel"))?;
					drop(waiting);
					Ok(PipeStream::new(stream))
				}),
			}))
		})
	}
}

pub(crate) struct UnixOffer(pub(crate) Weak<RemowtInner>);

impl PipeProvider<BifConfig> for UnixOffer {
	fn offer<'a>(
		&'a self,
		_to: &'a Address,
		hint: &'a str,
	) -> BoxFuture<'a, io::Result<Option<PipeOffer>>> {
		Box::pin(async move {
			let Some(inner) = self.0.upgrade() else {
				return Ok(None);
			};
			debug!(hint, "fast tunnel over ssh forwarding");
			let (listener, path) = Remowt(inner)
				.bind_runtime_unix(hint)
				.await
				.map_err(io::Error::other)?;
			Ok(Some(PipeOffer {
				ticket: path.into_string().into_bytes(),
				accept: Box::pin(async move {
					let stream = listener.accept().await.map_err(io::Error::other)?;
					Ok(PipeStream::new(stream))
				}),
			}))
		})
	}
}
