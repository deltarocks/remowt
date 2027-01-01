use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsFd as _, OwnedFd};
use std::sync::Mutex;

use anyhow::{Context as _, anyhow};
use bifrostlink::{Rpc, WeakRpc};
use camino::Utf8PathBuf;
use nix::unistd::{User, getgid, getuid};
use remowt_link_shared::generated::remowt::elevation::service::{self, Error};
use remowt_link_shared::generated::remowt::elevation::{ElevateFailed, Unavailable};
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::unix::pipe::Receiver;
use tokio::sync::{OnceCell, watch};
use tracing::warn;
use zbus::{Connection, Fd, OwnedObjectPath, Variant, proxy};

use crate::unix::answer_polkit;

const FIRST_WITH_RUN0: u32 = 256;

#[proxy(
	interface = "org.freedesktop.systemd1.Manager",
	default_service = "org.freedesktop.systemd1",
	default_path = "/org/freedesktop/systemd1"
)]
trait Manager {
	#[zbus(property)]
	fn version(&self) -> zbus::Result<String>;

	#[zbus(allow_interactive_auth)]
	fn start_transient_unit(
		&self,
		name: &str,
		mode: &str,
		properties: &[(&str, Variant<'_>)],
		aux: &[(&str, Vec<(&str, Variant<'_>)>)],
	) -> zbus::Result<OwnedObjectPath>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
	Privileged,
	Local,
	Process,
	LoginSession,
}

pub struct Elevation {
	rpc: WeakRpc<BifConfig>,
	role: Role,
	polkit: OnceCell<Connection>,
	running: Mutex<HashMap<String, watch::Receiver<()>>>,
}

impl Elevation {
	pub fn new(rpc: &Rpc<BifConfig>, role: Role) -> Self {
		Self {
			rpc: rpc.clone().downgrade(),
			role,
			polkit: OnceCell::new(),
			running: Mutex::default(),
		}
	}

	async fn polkit(&self) -> anyhow::Result<&Connection> {
		self.polkit
			.get_or_try_init(|| async {
				let rpc = self.rpc.clone().upgrade().context("the agent ends")?;
				answer_polkit(rpc, self.role == Role::LoginSession).await
			})
			.await
	}

	pub async fn answer(&self) {
		if matches!(self.role, Role::Process | Role::LoginSession)
			&& let Err(e) = self.polkit().await
		{
			warn!("polkit agent unavailable, continuing without it: {e}");
		}
	}

	async fn manager(&self) -> anyhow::Result<ManagerProxy<'_>> {
		anyhow::ensure!(self.role != Role::Privileged, "the agent is privileged");
		let manager = ManagerProxy::new(self.polkit().await?).await?;
		let version = manager.version().await?;
		let digits = version.split(|c: char| !c.is_ascii_digit()).next();
		let major: u32 = digits.unwrap_or_default().parse().unwrap_or_default();
		anyhow::ensure!(
			major >= FIRST_WITH_RUN0,
			"systemd {version} is older than {FIRST_WITH_RUN0}"
		);
		Ok(manager)
	}

	async fn start(
		&self,
		manager: &ManagerProxy<'_>,
		unit: String,
		socket: Utf8PathBuf,
		client_key: String,
		log: Utf8PathBuf,
	) -> anyhow::Result<String> {
		let rpc = self.rpc.clone().upgrade().context("the agent ends")?;
		let id = rpc.me().conn().context("the agent has no id")?;
		let exe = std::env::current_exe()?;
		let exe = exe.to_str().context("the agent's path is not utf-8")?;
		let id = id.to_string();
		let mut command = vec![exe, "real-agent", "--id", &id, "--privileged"];
		if self.role == Role::Local {
			command.push("--local");
		}
		command.extend(["--listen", socket.as_str(), "--client-key", &client_key]);

		let (said, says) = std::io::pipe()?;
		let says = OwnedFd::from(says);
		let errors = File::create(&log).with_context(|| format!("creating {log}"))?;
		let dir = std::env::current_dir()?;
		let dir = dir.to_str().context("the directory is not utf-8")?;
		let (uid, gid) = (getuid(), getgid());
		let user = User::from_uid(uid)?.map_or_else(|| uid.to_string(), |user| user.name);
		let fields: Vec<Vec<u8>> = vec![
			format!("ELEVATED_UID={uid}").into_bytes(),
			format!("ELEVATED_GID={gid}").into_bytes(),
			format!("ELEVATED_USER={user}").into_bytes(),
		];
		let env = vec![
			format!("SUDO_USER={user}"),
			format!("SUDO_UID={uid}"),
			format!("SUDO_GID={gid}"),
			"XDG_SESSION_CLASS=background-light".to_owned(),
		];
		let properties = [
			("Description", Variant::from("remowt privileged agent")),
			("CollectMode", Variant::from("inactive-or-failed")),
			("LogExtraFields", Variant::from(fields)),
			("PAMName", Variant::from("systemd-run0")),
			("IgnoreSIGPIPE", Variant::from(false)),
			("SendSIGHUP", Variant::from(true)),
			("Slice", Variant::from("user.slice")),
			("Type", Variant::from("exec")),
			("User", Variant::from("root")),
			("WorkingDirectory", Variant::from(dir)),
			(
				"StandardOutputFileDescriptor",
				Variant::from(Fd::from(says.as_fd())),
			),
			(
				"StandardErrorFileDescriptor",
				Variant::from(Fd::from(errors.as_fd())),
			),
			("Environment", Variant::from(env)),
			(
				"ExecStartEx",
				Variant::from(vec![(exe, command, vec!["no-env-expand"])]),
			),
		];
		manager
			.start_transient_unit(&unit, "fail", &properties, &[])
			.await?;
		drop(properties);
		drop(says);

		let mut said = BufReader::new(Receiver::from_owned_fd(said.into())?).lines();
		let key = said.next_line().await?.ok_or_else(|| {
			anyhow!("it exited before accepting a connection; its stderr is in {log}")
		})?;
		let (running, gone) = watch::channel(());
		self.running
			.lock()
			.expect("not poisoned")
			.insert(unit, gone);
		tokio::spawn(async move {
			while let Ok(Some(_)) = said.next_line().await {}
			drop(running);
		});
		Ok(key)
	}
}

pub struct Endpoints(pub std::sync::Arc<Elevation>);

impl service::Server<BifConfig> for Endpoints {
	async fn start(
		&self,
		_from: Address,
		unit: String,
		socket: Utf8PathBuf,
		client_key: String,
		log: Utf8PathBuf,
	) -> Result<String, Error> {
		let manager = self.0.manager().await.map_err(|e| Unavailable {
			message: format!("{e:#}"),
		})?;
		let key = self.0.start(&manager, unit, socket, client_key, log).await;
		key.map_err(|e| {
			ElevateFailed {
				message: format!("{e:#}"),
			}
			.into()
		})
	}

	async fn wait(&self, _from: Address, unit: String) -> Result<(), Error> {
		let gone = self
			.0
			.running
			.lock()
			.expect("not poisoned")
			.get(&unit)
			.cloned();
		if let Some(mut gone) = gone {
			while gone.changed().await.is_ok() {}
			self.0.running.lock().expect("not poisoned").remove(&unit);
		}
		Ok(())
	}
}
