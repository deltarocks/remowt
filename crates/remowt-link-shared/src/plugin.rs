use std::future::Future;

pub use crate::generated::remowt::plugin::Error;
use crate::generated::remowt::plugin::service;
pub use crate::generated::remowt::plugin::service::Client as PluginEndpointsClient;
use crate::{Address, BifConfig};

pub trait PluginHost: Send + Sync {
	fn load_plugin(&self, id: u16, name: String) -> impl Future<Output = Result<(), Error>> + Send;

	fn load_plugin_path(
		&self,
		id: u16,
		path: String,
	) -> impl Future<Output = Result<(), Error>> + Send;
}

pub struct PluginEndpoints<H>(pub H);

impl<H: PluginHost + 'static> service::Server<BifConfig> for PluginEndpoints<H> {
	async fn load_plugin(
		&self,
		_from: Address,
		id: u16,
		name: String,
	) -> Result<Result<(), Error>, crate::Error> {
		Ok(self.0.load_plugin(id, name).await)
	}
	async fn load_plugin_path(
		&self,
		_from: Address,
		id: u16,
		path: String,
	) -> Result<Result<(), Error>, crate::Error> {
		Ok(self.0.load_plugin_path(id, path).await)
	}
}
