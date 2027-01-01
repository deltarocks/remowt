use std::collections::HashMap;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use nix::unistd::{dup2_stderr, setsid};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tracing::{debug, warn};

use super::{AGENT_SOCKET, FromAgent, KIND, PROGRAMS, RELAY, ToAgent};
use crate::compositor::START;
use crate::compositor::place::{Held, Place};
use crate::compositor::supervisor::{Report, child, end_leftovers, own_scope, report};

const AGENT_LIMIT: Duration = Duration::from_secs(2);

#[derive(Serialize, Deserialize)]
pub struct Spec {
	pub name: String,
	pub bus: PathBuf,
	pub linked: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Running {
	pid: i32,
	pub unit: Option<String>,
}

impl Held for Running {
	fn pid(&self) -> i32 {
		self.pid
	}
}

pub async fn supervise(base: PathBuf, spec: &str) -> anyhow::Result<()> {
	if let Err(e) = hold(base, spec).await {
		report(&Report::<Running>::Failed(format!("{e:#}")));
		return Err(e);
	}
	Ok(())
}

async fn hold(base: PathBuf, spec: &str) -> anyhow::Result<()> {
	setsid().context("leaving the agent's session")?;
	let spec: Spec = serde_json::from_str(spec)?;
	let place = Place::new(base, &spec.name).map_err(|e| anyhow!(e))?;
	let Some(lock) = place.take().context("locking the session")? else {
		report(&Report::<Running>::Taken);
		return Ok(());
	};
	let mut stop = signal(SignalKind::terminate())?;
	place.fresh_dir()?;
	dup2_stderr(File::create(place.log())?)?;
	let unit = match spec.linked {
		true => None,
		false => own_scope(KIND, &spec.name).await,
	};
	let clients = UnixListener::bind(place.bus())?;
	let agents = UnixListener::bind(place.dir().join(AGENT_SOCKET))?;
	let programs = place.dir().join(PROGRAMS);
	std::fs::create_dir(&programs)?;
	std::os::unix::fs::symlink(
		format!("/proc/{}/exe", std::process::id()),
		programs.join("pkexec"),
	)?;
	let running = Running {
		pid: std::process::id() as i32,
		unit: unit.clone(),
	};
	place.announce(&running)?;
	report(&Report::Ready(Box::new(running)));
	tokio::select! {
		_ = stop.recv() => debug!("stopping"),
		() = serve(&spec, clients, agents) => {}
	}
	place.withdraw();
	end_leftovers(unit.as_deref()).await;
	place.clear()?;
	place.release(lock)?;
	Ok(())
}

#[derive(PartialEq, Eq)]
enum State {
	Waiting,
	Open,
	Closing,
}

struct Relay {
	client: Option<u32>,
	state: State,
	gate: OwnedWriteHalf,
}

enum Event {
	Ready(u32),
	Done(u32),
	Released(u32),
	Exited(u32),
	AgentGone(u64),
}

struct Relays {
	events: mpsc::UnboundedSender<Event>,
	relays: HashMap<u32, Relay>,
	agent: Option<(u64, mpsc::UnboundedSender<ToAgent>)>,
	attached: u64,
}

async fn serve(spec: &Spec, clients: UnixListener, agents: UnixListener) {
	let (events, mut happened) = mpsc::unbounded_channel();
	let mut relays = Relays {
		events,
		relays: HashMap::new(),
		agent: None,
		attached: 0,
	};
	let unattached = sleep(START);
	tokio::pin!(unattached);
	loop {
		if spec.linked && relays.attached > 0 && relays.agent.is_none() {
			return;
		}
		tokio::select! {
			accepted = clients.accept() => match accepted {
				Ok((client, _)) => {
					if let Err(e) = relays.open(&spec.bus, client) {
						warn!("refusing a connection: {e:#}");
					}
				}
				Err(e) => {
					warn!("accepting a connection failed: {e}");
					sleep(Duration::from_millis(100)).await;
				}
			},
			accepted = agents.accept() => match accepted {
				Ok((agent, _)) => relays.attach(agent),
				Err(e) => {
					warn!("accepting an agent failed: {e}");
					sleep(Duration::from_millis(100)).await;
				}
			},
			Some(event) = happened.recv() => relays.handle(event).await,
			() = &mut unattached, if spec.linked && relays.attached == 0 => return,
		}
	}
}

impl Relays {
	fn open(&mut self, bus: &Path, client: UnixStream) -> anyhow::Result<()> {
		let pid = client.peer_cred()?.pid().map(|pid| pid as u32);
		let (gate, theirs) = UnixStream::pair()?;
		let mut command = child(Path::new("/proc/self/exe"));
		command
			.arg0("remowt-agent")
			.arg(RELAY)
			.arg(bus)
			.stdin(Stdio::from(OwnedFd::from(theirs.into_std()?)))
			.stdout(Stdio::from(OwnedFd::from(client.into_std()?)));
		let mut process = command.spawn().context("starting a relay")?;
		drop(command);
		let relay = process.id().context("the relay ended")?;
		let (mut done, gate) = gate.into_split();
		let events = self.events.clone();
		tokio::spawn(async move {
			if done.read_u8().await.is_ok() {
				let _ = events.send(Event::Done(relay));
			}
		});
		let events = self.events.clone();
		tokio::spawn(async move {
			let _ = process.wait().await;
			let _ = events.send(Event::Exited(relay));
		});
		self.relays.insert(
			relay,
			Relay {
				client: pid,
				state: State::Waiting,
				gate,
			},
		);
		self.ask(ToAgent::Opened { relay, client: pid }, Event::Ready(relay));
		Ok(())
	}

	fn ask(&self, message: ToAgent, otherwise: Event) {
		let events = self.events.clone();
		let asked = self
			.agent
			.as_ref()
			.is_some_and(|(_, agent)| agent.send(message).is_ok());
		if !asked {
			let _ = events.send(otherwise);
			return;
		}
		tokio::spawn(async move {
			sleep(AGENT_LIMIT).await;
			let _ = events.send(otherwise);
		});
	}

	fn attach(&mut self, agent: UnixStream) {
		self.attached += 1;
		let id = self.attached;
		let (rx, mut tx) = agent.into_split();
		let (messages, mut queue) = mpsc::unbounded_channel::<ToAgent>();
		tokio::spawn(async move {
			while let Some(message) = queue.recv().await {
				let mut line = serde_json::to_vec(&message).expect("a message is plain data");
				line.push(b'\n');
				if tx.write_all(&line).await.is_err() {
					break;
				}
			}
		});
		let events = self.events.clone();
		tokio::spawn(async move {
			let mut lines = BufReader::new(rx).lines();
			while let Ok(Some(line)) = lines.next_line().await {
				let event = match serde_json::from_str(&line) {
					Ok(FromAgent::Ready { relay }) => Event::Ready(relay),
					Ok(FromAgent::Released { relay }) => Event::Released(relay),
					Err(e) => {
						warn!("an agent said something else: {e}");
						break;
					}
				};
				let _ = events.send(event);
			}
			let _ = events.send(Event::AgentGone(id));
		});
		for (relay, Relay { client, .. }) in &self.relays {
			let _ = messages.send(ToAgent::Opened {
				relay: *relay,
				client: *client,
			});
		}
		let _ = messages.send(ToAgent::Attached);
		self.agent = Some((id, messages));
	}

	async fn go(&mut self, relay: u32) {
		if let Some(relay) = self.relays.get_mut(&relay)
			&& relay.state == State::Waiting
		{
			relay.state = State::Open;
			let _ = relay.gate.write_u8(0).await;
		}
	}

	async fn handle(&mut self, event: Event) {
		match event {
			Event::Ready(relay) => self.go(relay).await,
			Event::Done(relay) => {
				if let Some(found) = self.relays.get_mut(&relay) {
					found.state = State::Closing;
					self.ask(ToAgent::Closed { relay }, Event::Released(relay));
				}
			}
			Event::Released(relay) => {
				self.relays.remove(&relay);
			}
			Event::Exited(relay) => {
				if self.relays.remove(&relay).is_some()
					&& let Some((_, agent)) = &self.agent
				{
					let _ = agent.send(ToAgent::Closed { relay });
				}
			}
			Event::AgentGone(id) => {
				if self
					.agent
					.as_ref()
					.is_none_or(|(current, _)| *current != id)
				{
					return;
				}
				self.agent = None;
				self.relays.retain(|_, relay| relay.state != State::Closing);
				let waiting: Vec<u32> = self.relays.keys().copied().collect();
				for relay in waiting {
					self.go(relay).await;
				}
			}
		}
	}
}
