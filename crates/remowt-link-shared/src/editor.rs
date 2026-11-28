use std::future::Future;

use bifrostlink::Rpc;

pub use crate::generated::remowt::editor::Error;
use crate::generated::remowt::editor::service;
pub use crate::generated::remowt::editor::service::Client as EditorEndpointsClient;
use crate::{Address, BifConfig};

pub trait EditorBackend: Send + Sync {
	fn open_editor(&self, socket_path: String) -> impl Future<Output = Result<(), Error>> + Send;
	fn expose_tcp(&self, addr: String) -> impl Future<Output = Result<u16, Error>> + Send;
	fn expose_udp(&self, addr: String) -> impl Future<Output = Result<u16, Error>> + Send;
}

pub struct EditorEndpoints<E>(pub E);

impl<E: EditorBackend + 'static> service::Server<BifConfig> for EditorEndpoints<E> {
	async fn open_editor(
		&self,
		_from: Address,
		socket_path: String,
	) -> Result<Result<(), Error>, crate::Error> {
		Ok(self.0.open_editor(socket_path).await)
	}

	async fn expose_tcp(
		&self,
		_from: Address,
		addr: String,
	) -> Result<Result<u16, Error>, crate::Error> {
		Ok(self.0.expose_tcp(addr).await)
	}

	async fn expose_udp(
		&self,
		_from: Address,
		addr: String,
	) -> Result<Result<u16, Error>, crate::Error> {
		Ok(self.0.expose_udp(addr).await)
	}
}

pub fn serve_editor<E>(rpc: &Rpc<BifConfig>, editor: E)
where
	E: EditorBackend + Send + Sync + 'static,
{
	service::Server::register_endpoints(EditorEndpoints(editor), rpc);
}
