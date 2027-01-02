use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use bifrostlink::{Rpc, WeakRpc};
use camino::Utf8PathBuf;
use remowt_link_shared::generated::remowt::subprocess::EnvVar;
use remowt_link_shared::generated::remowt::system_bus::service::{self, Error};
use remowt_link_shared::generated::remowt::system_bus::{BusFailed, Session};
use remowt_link_shared::{Address, BifConfig};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, warn};
use uuid::Uuid;
use zbus::Connection;
use zbus::address::transport::{Transport, UnixSocket};

use crate::compositor::supervisor::escaped;
use crate::supervised::Report;
use crate::supervised::place::{Place, base};
use crate::supervised::{POLL, START, end, start};
use crate::unix::{ProcessAgents, Program};

mod relay;
mod supervisor;

pub use relay::relay;
pub use supervisor::supervise;
use supervisor::{Running, Spec};

pub const SUPERVISOR: &str = "system-bus-session";
pub const RELAY: &str = "system-bus-relay";

const RETRY: Duration = Duration::from_secs(30);
const KIND: &str = "bus";
const AGENT_SOCKET: &str = "agent";
const PROGRAMS: &str = "bin";

#[derive(Serialize, Deserialize)]
enum ToAgent {
	Opened { relay: u32, client: Option<u32> },
	Closed { relay: u32 },
	Attached,
}

#[derive(Serialize, Deserialize)]
enum FromAgent {
	Ready { relay: u32 },
	Released { relay: u32 },
}

pub struct SystemBus {
	rpc: WeakRpc<BifConfig>,
	attached: tokio::sync::Mutex<HashMap<String, Attachment>>,
	own: tokio::sync::Mutex<Option<Own>>,
}

enum Own {
	Attached(Attachment, Vec<EnvVar>),
	Failed(Instant),
}

struct Attachment(JoinHandle<()>);
impl Drop for Attachment {
	fn drop(&mut self) {
		self.0.abort();
	}
}

impl SystemBus {
	pub fn new(rpc: &Rpc<BifConfig>) -> Self {
		Self {
			rpc: rpc.clone().downgrade(),
			attached: tokio::sync::Mutex::default(),
			own: tokio::sync::Mutex::default(),
		}
	}

	pub async fn child_env(&self) -> Vec<EnvVar> {
		let mut own = self.own.lock().await;
		match &*own {
			Some(Own::Attached(task, env)) if !task.0.is_finished() => return env.clone(),
			Some(Own::Failed(at)) if at.elapsed() < RETRY => return Vec::new(),
			_ => {}
		}
		if let Err(e) = reach_system_bus().await {
			debug!("what the agent starts now has no system bus: {e:#}");
			*own = None;
			return Vec::new();
		}
		match self.open().await {
			Ok((attachment, env)) => {
				*own = Some(Own::Attached(attachment, env.clone()));
				env
			}
			Err(e) => {
				debug!("what the agent starts uses the system bus directly: {e:#}");
				*own = Some(Own::Failed(Instant::now()));
				Vec::new()
			}
		}
	}

	async fn open(&self) -> anyhow::Result<(Attachment, Vec<EnvVar>)> {
		let name = format!("agent-{}", &Uuid::new_v4().simple().to_string()[..16]);
		let place = Place::new(base(KIND)?, &name).map_err(|e| anyhow!(e))?;
		run(&place, &name, true).await?;
		let attachment = self.attach(&place, &name, None).await?;
		let mut path = place.dir().join(PROGRAMS).into_os_string();
		if let Some(rest) = std::env::var_os("PATH") {
			path.push(":");
			path.push(rest);
		}
		let path = path
			.into_string()
			.map_err(|path| anyhow!("{path:?} is not utf8"))?;
		let path = EnvVar {
			key: "PATH".to_owned(),
			value: path,
		};
		Ok((attachment, vec![address(&place), path]))
	}

	async fn ensure(&self, name: String) -> anyhow::Result<Session> {
		let mut attached = self.attached.lock().await;
		let place = Place::new(base(KIND)?, &name).map_err(|e| anyhow!(e))?;
		let running = run(&place, &name, false).await?;
		if attached.get(&name).is_none_or(|task| task.0.is_finished()) {
			attached.remove(&name);
			let task = self.attach(&place, &name, Some(name.clone())).await?;
			attached.insert(name, task);
		}
		let programs = Utf8PathBuf::from_path_buf(place.dir().join(PROGRAMS))
			.map_err(|path| anyhow!("{path:?} is not utf8"))?;
		Ok(Session {
			env: vec![address(&place)],
			programs,
			unit: running.unit,
		})
	}

	async fn attach(
		&self,
		place: &Place,
		name: &str,
		shown: Option<String>,
	) -> anyhow::Result<Attachment> {
		let programs = Arc::new(Mutex::new(HashMap::new()));
		let conn = Connection::system().await?;
		let rpc = self.rpc.clone().upgrade().context("the agent ends")?;
		let agents = ProcessAgents::new(conn, rpc, shown, programs.clone()).await?;
		let stream = UnixStream::connect(place.dir().join(AGENT_SOCKET))
			.await
			.context("reaching the session")?;
		let (known, attached) = oneshot::channel();
		let name = name.to_owned();
		let task = Attachment(tokio::spawn(async move {
			if let Err(e) = answer(stream, &agents, &programs, known).await {
				warn!("no longer answering polkit for {name}: {e:#}");
			}
		}));
		timeout(START, attached)
			.await
			.context("reaching the session")?
			.context("the session ended")?;
		Ok(task)
	}
}

fn address(place: &Place) -> EnvVar {
	EnvVar {
		key: "DBUS_SYSTEM_BUS_ADDRESS".to_owned(),
		value: format!("unix:path={}", escaped(&place.bus())),
	}
}

async fn run(place: &Place, name: &str, linked: bool) -> anyhow::Result<Running> {
	let deadline = Instant::now() + START;
	loop {
		if let Some(running) = place.running()? {
			return Ok(running);
		}
		if place.holder()?.is_none() {
			let spec = Spec {
				name: name.to_owned(),
				bus: system_socket()?,
				linked,
			};
			match start(SUPERVISOR, base(KIND)?, &spec).await? {
				Report::Ready(running) => return Ok(*running),
				Report::Taken => {}
				Report::Failed(message) => bail!(message),
			}
		}
		if Instant::now() > deadline {
			bail!("it is not ready after {START:?}");
		}
		sleep(POLL).await;
	}
}

async fn reach_system_bus() -> anyhow::Result<()> {
	UnixStream::connect(system_socket()?)
		.await
		.context("reaching the system bus")?;
	Ok(())
}

fn system_socket() -> anyhow::Result<std::path::PathBuf> {
	let address = zbus::Address::system()?;
	match address.transport() {
		Transport::Unix(unix) => match unix.path() {
			UnixSocket::File(path) => Ok(path.clone()),
			_ => bail!("the system bus {address} has no path"),
		},
		_ => bail!("the system bus {address} is not a unix socket"),
	}
}

async fn answer(
	stream: UnixStream,
	agents: &ProcessAgents,
	programs: &Mutex<HashMap<u32, Program>>,
	known: oneshot::Sender<()>,
) -> anyhow::Result<()> {
	let mut known = Some(known);
	let (rx, mut tx) = stream.into_split();
	let mut lines = BufReader::new(rx).lines();
	while let Some(line) = lines.next_line().await? {
		let reply = match serde_json::from_str(&line)? {
			ToAgent::Opened { relay, client } => {
				let program = Program { client };
				programs
					.lock()
					.expect("not poisoned")
					.insert(relay, program);
				if let Err(e) = agents.register(relay).await {
					warn!("polkit doesn't take an agent for process {relay}: {e:#}");
				}
				FromAgent::Ready { relay }
			}
			ToAgent::Closed { relay } => {
				agents.unregister(relay).await;
				programs.lock().expect("not poisoned").remove(&relay);
				FromAgent::Released { relay }
			}
			ToAgent::Attached => {
				if let Some(known) = known.take() {
					let _ = known.send(());
				}
				continue;
			}
		};
		let mut line = serde_json::to_vec(&reply)?;
		line.push(b'\n');
		tx.write_all(&line).await?;
	}
	Ok(())
}

fn failed(e: anyhow::Error) -> Error {
	BusFailed {
		message: format!("{e:#}"),
	}
	.into()
}

pub struct Endpoints(pub Arc<SystemBus>);

impl service::Server<BifConfig> for Endpoints {
	async fn ensure(&self, _from: Address, name: String) -> Result<Session, Error> {
		self.0.ensure(name).await.map_err(failed)
	}

	async fn stop(&self, _from: Address, name: String) -> Result<(), Error> {
		let mut attached = self.0.attached.lock().await;
		attached.remove(&name);
		let end = async {
			let place = Place::new(base(KIND)?, &name).map_err(|e| anyhow!(e))?;
			end(&place).await
		};
		end.await.map_err(failed)
	}
}
