use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use remowt_link_shared::generated::remowt::guest::service::Server;
use remowt_link_shared::generated::remowt::guest::{Error, ShareBacking};
use remowt_link_shared::{Address, BifConfig};
use tokio::sync::watch;

use crate::share_layout::{Backing, ShareLayout, checked_secret};

#[derive(Clone)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) struct Secret {
	pub generation: u64,
	pub value: String,
	pub layout: Option<Arc<ShareLayout>>,
}

pub(crate) enum Mode {
	Fixed(Option<ShareLayout>),
	Configurable,
}

pub(crate) type Outcome = Result<String, String>;

pub(crate) struct ShareState {
	secret: watch::Sender<Option<Secret>>,
	outcome: watch::Sender<Option<(u64, Outcome)>>,
	generation: AtomicU64,
	mode: Mode,
	current: watch::Sender<Option<Arc<ShareLayout>>>,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
impl ShareState {
	pub(crate) fn new() -> Arc<Self> {
		Self::with_mode(Mode::Fixed(None))
	}

	pub(crate) fn fixed(layout: Option<ShareLayout>) -> Arc<Self> {
		Self::with_mode(Mode::Fixed(layout))
	}

	pub(crate) fn configurable() -> Arc<Self> {
		Self::with_mode(Mode::Configurable)
	}

	fn with_mode(mode: Mode) -> Arc<Self> {
		Arc::new(Self {
			secret: watch::channel(None).0,
			outcome: watch::channel(None).0,
			generation: AtomicU64::new(0),
			mode,
			current: watch::channel(None).0,
		})
	}

	pub(crate) fn set_current(&self, layout: Option<Arc<ShareLayout>>) {
		self.current.send_replace(layout);
	}

	fn has_layout(&self) -> bool {
		match &self.mode {
			Mode::Fixed(_) => true,
			Mode::Configurable => self.current.borrow().is_some(),
		}
	}

	pub(crate) fn secrets(&self) -> watch::Receiver<Option<Secret>> {
		self.secret.subscribe()
	}

	pub(crate) fn failed(&self, generation: u64, error: String) {
		self.outcome.send_replace(Some((generation, Err(error))));
	}

	pub(crate) fn lost(&self) {
		self.outcome.send_replace(None);
	}

	pub(crate) fn mapped(&self, generation: u64, root: String) {
		self.outcome.send_replace(Some((generation, Ok(root))));
	}

	fn mapped_with(&self, value: &str, layout: Option<&ShareLayout>) -> Option<String> {
		if layout.is_some_and(|layout| self.current.borrow().as_deref() != Some(layout)) {
			return None;
		}
		let generation = self
			.secret
			.borrow()
			.as_ref()
			.filter(|latest| latest.value == value)?
			.generation;
		match &*self.outcome.borrow() {
			Some((mapped, Ok(root))) if *mapped == generation => Some(root.clone()),
			_ => None,
		}
	}

	async fn map(&self, value: String, layout: Option<Arc<ShareLayout>>) -> Outcome {
		if let Some(root) = self.mapped_with(&value, layout.as_deref()) {
			return Ok(root);
		}
		let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
		let mut outcomes = self.outcome.subscribe();
		self.secret.send_replace(Some(Secret {
			generation,
			value,
			layout,
		}));
		let outcome = outcomes
			.wait_for(|o| o.as_ref().is_some_and(|(g, _)| *g >= generation))
			.await
			.map(|o| o.as_ref().map(|(_, outcome)| outcome.clone()));
		match outcome {
			Ok(Some(outcome)) => outcome,
			_ => Err("the share mapping stopped".to_owned()),
		}
	}
}

pub(crate) struct Guest(pub Option<Arc<ShareState>>);

impl Server<BifConfig> for Guest {
	async fn map_share(
		&self,
		from: Address,
		secret: String,
	) -> Result<Result<String, Error>, remowt_link_shared::Error> {
		if from != Address::User {
			return Ok(Err(Error::NotHost));
		}
		let Some(share) = &self.0 else {
			return Ok(Err(Error::NoShare));
		};
		if !share.has_layout() {
			return Ok(Err(Error::NoShare));
		}
		Ok(share.map(secret, None).await.map_err(Error::Map))
	}

	async fn configure_share(
		&self,
		from: Address,
		root: String,
		backing: ShareBacking,
		owned: Vec<String>,
		secret: String,
	) -> Result<Result<String, Error>, remowt_link_shared::Error> {
		if from != Address::User {
			return Ok(Err(Error::NotHost));
		}
		let Some(share) = &self.0 else {
			return Ok(Err(Error::NoShare));
		};
		let backing = Backing {
			server: backing.server,
			port: backing.port,
			share: backing.share,
			user: backing.user,
		};
		let layout = match ShareLayout::checked(&root, backing, owned) {
			Ok(layout) => layout,
			Err(reason) => return Ok(Err(Error::Invalid(reason))),
		};
		if let Err(reason) = checked_secret(&secret) {
			return Ok(Err(Error::Invalid(reason)));
		}
		let layout = match &share.mode {
			Mode::Fixed(Some(fixed)) if *fixed == layout => None,
			Mode::Fixed(_) => {
				return Ok(Err(Error::Invalid(
					"the service's layout is set by its install flags (--layout-*); install it with --guestfs and no layout to set the layout from the host".to_owned(),
				)));
			}
			Mode::Configurable => Some(Arc::new(layout)),
		};
		Ok(share.map(secret, layout).await.map_err(Error::Map))
	}
}

#[cfg(test)]
mod tests {
	use bifrostlink::Rtt;
	use remowt_link_shared::ConnId;
	use remowt_link_shared::generated::remowt::guest::service::Client;
	use remowt_link_shared::port::child_port;

	use super::*;

	#[tokio::test]
	async fn only_the_host_may_send_the_secret() {
		let share = ShareState::new();
		let guest = Guest(Some(share.clone()));
		let conn = ConnId::generate();
		for from in [
			Address::Agent(conn),
			Address::AgentPrivileged(conn),
			Address::Plugin(conn, 1),
			Address::Ephemeral(Some(conn), conn.0),
		] {
			assert_eq!(
				guest
					.map_share(from, "hunter2".to_owned())
					.await
					.expect("answered"),
				Err(Error::NotHost)
			);
		}
		assert!(share.secrets().borrow().is_none());
	}

	fn backing() -> ShareBacking {
		ShareBacking {
			server: "s".to_owned(),
			port: None,
			share: "p".to_owned(),
			user: "u".to_owned(),
		}
	}

	#[tokio::test]
	async fn only_the_host_may_configure_the_share() {
		let share = ShareState::configurable();
		let guest = Guest(Some(share.clone()));
		let conn = ConnId::generate();
		for from in [Address::Agent(conn), Address::Plugin(conn, 1)] {
			assert_eq!(
				guest
					.configure_share(
						from,
						r"D:\ws".to_owned(),
						backing(),
						vec![],
						"hunter2".to_owned()
					)
					.await
					.expect("answered"),
				Err(Error::NotHost)
			);
		}
		assert!(share.secrets().borrow().is_none());
	}

	#[tokio::test]
	async fn an_agent_without_sbx_guestfs_cannot_be_configured() {
		assert_eq!(
			Guest(None)
				.configure_share(
					Address::User,
					r"D:\ws".to_owned(),
					backing(),
					vec![],
					"hunter2".to_owned()
				)
				.await
				.expect("answered"),
			Err(Error::NoShare)
		);
	}

	#[tokio::test]
	async fn map_share_without_a_layout_yet_says_there_is_no_share() {
		assert_eq!(
			Guest(Some(ShareState::configurable()))
				.map_share(Address::User, "hunter2".to_owned())
				.await
				.expect("answered"),
			Err(Error::NoShare)
		);
	}

	#[tokio::test]
	async fn an_agent_without_a_share_says_so() {
		assert_eq!(
			Guest(None)
				.map_share(Address::User, "hunter2".to_owned())
				.await
				.expect("answered"),
			Err(Error::NoShare)
		);
	}

	#[tokio::test]
	async fn a_plugin_linked_to_the_agent_is_refused() {
		let conn = ConnId::generate();
		let agent = bifrostlink::Rpc::<BifConfig>::new(Address::Agent(conn));
		let share = ShareState::new();
		Guest(Some(share.clone())).register_endpoints(&agent);
		let plugin = bifrostlink::Rpc::<BifConfig>::new(Address::Plugin(conn, 7));
		let (ar, pw) = tokio::io::duplex(1 << 16);
		let (pr, aw) = tokio::io::duplex(1 << 16);
		agent
			.add_direct(plugin.me(), child_port(ar, aw), Rtt(0))
			.expect("fresh link");
		plugin
			.add_direct(agent.me(), child_port(pr, pw), Rtt(0))
			.expect("fresh link");
		let client = Client::<BifConfig>::new(plugin.remote(agent.me()));
		let answer = tokio::time::timeout(
			std::time::Duration::from_secs(10),
			client.map_share("hunter2".to_owned()),
		)
		.await
		.expect("in time")
		.expect("linked");
		assert_eq!(answer, Err(Error::NotHost));
		assert!(share.secrets().borrow().is_none());
	}
}
