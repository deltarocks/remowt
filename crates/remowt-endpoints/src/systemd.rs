use remowt_link_shared::generated::remowt::systemd::UnitFailed;
use remowt_link_shared::generated::remowt::systemd::service;
pub use remowt_link_shared::generated::remowt::systemd::service::Client as SystemdClient;
pub use remowt_link_shared::generated::remowt::systemd::service::Error;
use remowt_link_shared::{Address, BifConfig};
use zbus::proxy;
use zbus::zvariant::OwnedObjectPath;

pub struct Systemd;

#[proxy(
	interface = "org.freedesktop.systemd1.Manager",
	default_service = "org.freedesktop.systemd1",
	default_path = "/org/freedesktop/systemd1"
)]
trait Manager {
	fn start_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
	fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
}

async fn manager() -> Result<ManagerProxy<'static>, Error> {
	let conn = zbus::Connection::system().await.map_err(|e| {
		Error::UnitFailed(UnitFailed {
			message: e.to_string(),
		})
	})?;
	ManagerProxy::new(&conn).await.map_err(|e| {
		Error::UnitFailed(UnitFailed {
			message: e.to_string(),
		})
	})
}

impl Systemd {
	async fn start(&self, unit: String) -> Result<(), Error> {
		manager()
			.await?
			.start_unit(&unit, "replace")
			.await
			.map_err(|e| {
				Error::UnitFailed(UnitFailed {
					message: e.to_string(),
				})
			})?;
		Ok(())
	}
	async fn stop(&self, unit: String) -> Result<(), Error> {
		manager()
			.await?
			.stop_unit(&unit, "replace")
			.await
			.map_err(|e| {
				Error::UnitFailed(UnitFailed {
					message: e.to_string(),
				})
			})?;
		Ok(())
	}
}

impl service::Server<BifConfig> for Systemd {
	async fn start(&self, _from: Address, unit: String) -> Result<(), Error> {
		Systemd::start(self, unit).await
	}
	async fn stop(&self, _from: Address, unit: String) -> Result<(), Error> {
		Systemd::stop(self, unit).await
	}
}
