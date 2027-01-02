use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure};
use camino::Utf8PathBuf;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use remowt_link_shared::generated::remowt::compositor::service::{self, Error};
use remowt_link_shared::generated::remowt::compositor::{
	AttachFailed, BadSpec, Gpu, IoFailed, Keyboard, Mode, NotRunning, ScreenSize, Session,
	SessionSpec, StartFailed, StopFailed,
};
use remowt_link_shared::generated::remowt::subprocess::EnvVar;
use remowt_link_shared::pipe::Pipe;
use remowt_link_shared::window::{Command as WindowCommand, Role, send};
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::{Instant, sleep, timeout};

pub mod place;
pub mod supervisor;

use place::{Place, Running, Spec};
use serde::Serialize;
use serde::de::DeserializeOwned;
pub use supervisor::supervise;
use supervisor::{OF_THE_AGENT, Report};

pub const SUPERVISOR: &str = "compositor-session";

pub const START: Duration = Duration::from_secs(45);
const STOP: Duration = Duration::from_secs(20);
pub const POLL: Duration = Duration::from_millis(20);
const AUTO: &str = "auto";
const NONE: &str = "none";

pub struct Compositor;

fn bad_spec(message: String) -> Error {
	BadSpec { message }.into()
}

fn start_failed(message: impl ToString) -> Error {
	StartFailed {
		message: message.to_string(),
	}
	.into()
}

fn stop_failed(message: impl ToString) -> Error {
	StopFailed {
		message: message.to_string(),
	}
	.into()
}

fn attach_failed(e: io::Error) -> Error {
	AttachFailed {
		message: e.to_string(),
	}
	.into()
}

fn io_failed(e: io::Error) -> Error {
	IoFailed {
		message: e.to_string(),
	}
	.into()
}

fn base() -> Result<PathBuf, Error> {
	place::base("gui").map_err(io_failed)
}

fn place(name: &str) -> Result<Place, Error> {
	Place::new(base()?, name).map_err(bad_spec)
}

fn wanted(spec: SessionSpec) -> Result<Spec, Error> {
	let SessionSpec {
		name,
		mode,
		size: ScreenSize { width, height },
		keyboard,
		gpu,
	} = spec;
	if ![width, height]
		.iter()
		.all(|side| (64..=8192).contains(side))
	{
		return Err(bad_spec(format!(
			"the size {width}x{height} is not from 64x64 to 8192x8192"
		)));
	}
	let gpu = match gpu {
		Gpu::Auto => AUTO.to_owned(),
		Gpu::None => NONE.to_owned(),
		Gpu::Node(node) if node.is_absolute() => node.into_string(),
		Gpu::Node(node) => return Err(bad_spec(format!("the device {node} is not absolute"))),
	};
	Ok(Spec {
		name,
		mode: match mode {
			Mode::Vnc => place::Mode::Vnc,
			Mode::Windows => place::Mode::Windows,
		},
		width,
		height,
		keyboard: place::Keyboard {
			rules: keyboard.rules,
			model: keyboard.model,
			layout: keyboard.layout,
			variant: keyboard.variant,
			options: keyboard.options,
		},
		gpu,
	})
}

fn session(running: Running) -> Result<Session, Error> {
	let env = running.env().map(|(key, value)| EnvVar {
		key: key.to_owned(),
		value,
	});
	let Running {
		spec,
		display,
		unit,
		..
	} = running;
	let display = Utf8PathBuf::from_path_buf(display)
		.map_err(|path| io_failed(io::Error::other(format!("{path:?} is not utf8"))))?;
	let keyboard = spec.keyboard;
	Ok(Session {
		spec: SessionSpec {
			name: spec.name,
			mode: match spec.mode {
				place::Mode::Vnc => Mode::Vnc,
				place::Mode::Windows => Mode::Windows,
			},
			size: ScreenSize {
				width: spec.width,
				height: spec.height,
			},
			keyboard: Keyboard {
				rules: keyboard.rules,
				model: keyboard.model,
				layout: keyboard.layout,
				variant: keyboard.variant,
				options: keyboard.options,
			},
			gpu: match spec.gpu.as_str() {
				AUTO => Gpu::Auto,
				NONE => Gpu::None,
				node => Gpu::Node(node.into()),
			},
		},
		display,
		env: env.into(),
		unit,
	})
}

pub async fn start<T: DeserializeOwned>(
	supervisor: &str,
	base: PathBuf,
	spec: &impl Serialize,
) -> anyhow::Result<Report<T>> {
	let spec = serde_json::to_string(spec)?;
	let command = supervisor;
	let mut process = Command::new("/proc/self/exe");
	for key in OF_THE_AGENT {
		process.env_remove(key);
	}
	let mut supervisor = process
		.arg0("remowt-agent")
		.arg(command)
		.arg(base)
		.current_dir("/")
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()?;
	let pid = supervisor.id();
	let mut told = supervisor.stdin.take().expect("piped");
	told.write_all(spec.as_bytes()).await?;
	drop(told);
	let mut out = BufReader::new(supervisor.stdout.take().expect("piped"));
	tokio::spawn(async move { supervisor.wait().await });
	let mut line = String::new();
	match timeout(START, out.read_line(&mut line)).await {
		Ok(read) => read?,
		Err(_) => {
			if let Some(pid) = pid {
				let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
			}
			bail!("it is not ready after {START:?}");
		}
	};
	if line.is_empty() {
		bail!("its supervisor ended without a word");
	}
	Ok(serde_json::from_str(&line)?)
}

pub async fn end(place: &Place) -> anyhow::Result<()> {
	let Some(holder) = place.holder()? else {
		return Ok(());
	};
	ensure!(holder.as_raw() > 0, "it runs in another pid namespace");
	for signal in [Signal::SIGTERM, Signal::SIGKILL] {
		let _ = kill(holder, signal);
		let deadline = Instant::now() + STOP;
		while Instant::now() < deadline {
			if place.holder()? != Some(holder) {
				return Ok(());
			}
			sleep(POLL).await;
		}
	}
	bail!("process {holder} does not end")
}

impl Compositor {
	async fn ensure(&self, spec: SessionSpec) -> Result<Session, Error> {
		let spec = wanted(spec)?;
		let place = place(&spec.name)?;
		let deadline = Instant::now() + START;
		loop {
			if let Some(running) = place.running().map_err(io_failed)? {
				return session(running);
			}
			if place.holder().map_err(io_failed)?.is_none() {
				match start(SUPERVISOR, base()?, &spec)
					.await
					.map_err(start_failed)?
				{
					Report::Ready(running) => return session(*running),
					Report::Taken => {}
					Report::Failed(message) => return Err(start_failed(message)),
				}
			}
			if Instant::now() > deadline {
				return Err(start_failed(format!("it is not ready after {START:?}")));
			}
			sleep(POLL).await;
		}
	}

	async fn attach(
		&self,
		name: String,
		mode: place::Mode,
		greeting: &[u8],
		tunnel: Pipe,
	) -> Result<(), Error> {
		let place = place(&name)?;
		let Some(running) = place.running::<Running>().map_err(io_failed)? else {
			return Err(NotRunning { name }.into());
		};
		if running.spec.mode != mode {
			return Err(attach_failed(io::Error::other(format!(
				"the mode of the session is {:?}",
				running.spec.mode
			))));
		}
		let mut viewer = UnixStream::connect(place.viewers(mode))
			.await
			.map_err(attach_failed)?;
		viewer.write_all(greeting).await.map_err(attach_failed)?;
		let mut stream = tunnel
			.connect()
			.await
			.map_err(|e| attach_failed(io::Error::other(e.to_string())))?;
		tokio::spawn(async move {
			let _ = tokio::io::copy_bidirectional(&mut stream, &mut viewer).await;
		});
		Ok(())
	}

	async fn stop(&self, name: String) -> Result<(), Error> {
		let place = place(&name)?;
		end(&place).await.map_err(stop_failed)
	}
}

impl service::Server<BifConfig> for Compositor {
	async fn ensure(&self, _from: Address, spec: SessionSpec) -> Result<Session, Error> {
		Compositor::ensure(self, spec).await
	}

	async fn attach(&self, _from: Address, name: String, tunnel: Pipe) -> Result<(), Error> {
		Compositor::attach(self, name, place::Mode::Vnc, &[], tunnel).await
	}

	async fn attach_windows(
		&self,
		_from: Address,
		name: String,
		role: Role,
		tunnel: Pipe,
	) -> Result<(), Error> {
		let mut greeting = Vec::new();
		send(&mut greeting, &WindowCommand::Role(role)).map_err(attach_failed)?;
		Compositor::attach(self, name, place::Mode::Windows, &greeting, tunnel).await
	}

	async fn status(&self, _from: Address, name: String) -> Result<Option<Session>, Error> {
		let running = place(&name)?.running().map_err(io_failed)?;
		running.map(session).transpose()
	}

	async fn stop(&self, _from: Address, name: String) -> Result<(), Error> {
		Compositor::stop(self, name).await
	}

	async fn list(&self, _from: Address) -> Result<Vec<Session>, Error> {
		let mut sessions = Vec::new();
		for place in Place::all(&base()?).map_err(io_failed)? {
			if let Some(running) = place.running().map_err(io_failed)? {
				sessions.push(session(running)?);
			}
		}
		Ok(sessions)
	}
}
