use std::future::Future;

use bifrostlink::Resource;

use crate::generated::remowt::plugin::service;
pub use crate::generated::remowt::plugin::service::Client as PluginEndpointsClient;
pub use crate::generated::remowt::plugin::service::Error;
use crate::{Address, BifConfig};

pub trait PluginHost: Send + Sync {
	fn load_plugin(
		&self,
		id: u16,
		name: String,
	) -> impl Future<Output = Result<Resource<()>, Error>> + Send;

	fn load_plugin_path(
		&self,
		id: u16,
		path: String,
	) -> impl Future<Output = Result<Resource<()>, Error>> + Send;
}

pub struct PluginEndpoints<H>(pub H);

impl<H: PluginHost + 'static> service::Server<BifConfig> for PluginEndpoints<H> {
	async fn load_plugin(
		&self,
		_from: Address,
		id: u16,
		name: String,
	) -> Result<Resource<()>, Error> {
		self.0.load_plugin(id, name).await
	}
	async fn load_plugin_path(
		&self,
		_from: Address,
		id: u16,
		path: String,
	) -> Result<Resource<()>, Error> {
		self.0.load_plugin_path(id, path).await
	}
}
