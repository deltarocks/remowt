use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use remowt_endpoints::pty::Foreground;
use remowt_endpoints::subprocess::ExitStatus;
use remowt_link_shared::generated::remowt::shell_session::service::{self, Error};
use remowt_link_shared::generated::remowt::shell_session::{
	AttachFailed, Attached, BadSpec, Detached, IoFailed, NameTaken, NotRunning, Replay, Screen,
	Session, SessionSpec, SizeAt, StartFailed, StopFailed, attached,
};
use remowt_link_shared::pipe::{Pipe, PipeStream};
use remowt_link_shared::{Address, BifConfig};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tracing::debug;

use crate::compositor::place::{Place, base};
use crate::compositor::supervisor::Report;
use crate::compositor::{end, start};

mod holder;
mod log;
mod wire;

pub use holder::hold;
use holder::{Running, Spec};
use wire::{Front, Hello, Size, Welcome};

pub const HOLDER: &str = "shell-session";

const KIND: &str = "shell";
const SOCKET: &str = "shell";
const STEP: Duration = Duration::from_secs(10);
const BUFFER: usize = 64 << 10;

pub struct ShellSessions;

fn io_failed(e: impl ToString) -> Error {
	IoFailed {
		message: e.to_string(),
	}
	.into()
}

fn place(name: &str) -> Result<Place, Error> {
	let base = base(KIND).map_err(io_failed)?;
	Place::new(base, name).map_err(|message| BadSpec { message }.into())
}

fn session(running: Running) -> Session {
	Session {
		name: running.name,
		label: running.label,
		program: running.program,
		unit: running.unit,
		attachable: (wire::OLDEST..=wire::VERSION).contains(&running.version),
	}
}

enum Frame {
	Resize(u16, u16),
	Keep(Size, Vec<u8>, oneshot::Sender<()>),
	Foreground(oneshot::Sender<Front>),
}

struct Attachment {
	id: [u8; 16],
	replay: Mutex<Replay>,
	frames: mpsc::Sender<Frame>,
	end: watch::Receiver<Option<ExitStatus>>,
}

impl Attachment {
	async fn send(&self, frame: Frame) -> Result<(), attached::Error> {
		let sent = self.frames.send(frame).await;
		Ok(sent.map_err(|_| Detached {})?)
	}
}

impl attached::Server for Attachment {
	fn resume_id(&self) -> Option<Vec<u8>> {
		Some(self.id.to_vec())
	}

	async fn replay(&self) -> Result<Replay, attached::Error> {
		Ok(self.replay.lock().expect("not poisoned").clone())
	}

	async fn resize(&self, cols: u16, rows: u16) -> Result<(), attached::Error> {
		self.send(Frame::Resize(cols, rows)).await
	}

	async fn wait(&self) -> Result<ExitStatus, attached::Error> {
		let mut end = self.end.clone();
		let end = end.wait_for(Option::is_some).await;
		Ok(end.map_err(|_| Detached {})?.clone().expect("it ended"))
	}

	async fn foreground(&self) -> Result<Foreground, attached::Error> {
		let (answer, answered) = oneshot::channel();
		self.send(Frame::Foreground(answer)).await?;
		let Front { program, cwd } = answered.await.map_err(|_| Detached {})?;
		Ok(Foreground {
			program,
			cwd: cwd.map(Into::into),
		})
	}

	async fn keep(&self, screen: Screen) -> Result<(), attached::Error> {
		let SizeAt { at, cols, rows } = screen.size;
		let size = Size { at, cols, rows };
		let (kept, done) = oneshot::channel();
		self.send(Frame::Keep(size, screen.data.to_vec(), kept))
			.await?;
		Ok(done.await.map_err(|_| Detached {})?)
	}
}

async fn welcomed(stream: &mut UnixStream) -> anyhow::Result<(Welcome, Vec<u8>)> {
	let hello = Hello {
		version: wire::VERSION,
	};
	wire::send_json(stream, wire::HELLO, &hello).await?;
	let Some((wire::WELCOME, welcome)) = wire::receive(stream).await? else {
		bail!("its holder does not answer");
	};
	let welcome: Welcome = serde_json::from_slice(&welcome)?;
	if welcome.screen.is_none() {
		return Ok((welcome, Vec::new()));
	}
	match wire::receive(stream).await? {
		Some((wire::SCREEN, screen)) => Ok((welcome, screen)),
		_ => bail!("its holder sent no screen"),
	}
}

fn replay(welcome: Welcome, screen: Vec<u8>) -> Replay {
	let size = |Size { at, cols, rows }| SizeAt { at, cols, rows };
	Replay {
		screen: welcome.screen.map(|at| Screen {
			size: size(at),
			data: screen,
		}),
		start: welcome.start,
		seen: welcome.seen,
		sizes: welcome.sizes.into_iter().map(size).collect(),
	}
}

#[derive(Default)]
struct Waiting {
	foreground: VecDeque<oneshot::Sender<Front>>,
	kept: VecDeque<oneshot::Sender<()>>,
}

type Asked = Arc<Mutex<Waiting>>;

async fn to_holder(
	mut to: OwnedWriteHalf,
	mut input: impl tokio::io::AsyncRead + Unpin,
	mut frames: mpsc::Receiver<Frame>,
	asked: Asked,
) -> anyhow::Result<()> {
	let mut buffer = vec![0; BUFFER];
	loop {
		tokio::select! {
			frame = frames.recv() => match frame {
				Some(Frame::Resize(cols, rows)) => {
					let size = Size { at: 0, cols, rows };
					wire::send_json(&mut to, wire::RESIZE, &size).await?;
				}
				Some(Frame::Keep(size, data, kept)) => {
					asked.lock().expect("not poisoned").kept.push_back(kept);
					wire::send(&mut to, wire::KEEP, &[&wire::screen(size), &data]).await?;
				}
				Some(Frame::Foreground(answer)) => {
					asked.lock().expect("not poisoned").foreground.push_back(answer);
					wire::send(&mut to, wire::ASK_FOREGROUND, &[]).await?;
				}
				None => bail!("the client released it"),
			},
			read = input.read(&mut buffer) => match read? {
				0 => bail!("the client closed its pipe"),
				n => wire::send(&mut to, wire::INPUT, &[&buffer[..n]]).await?,
			},
		}
	}
}

async fn from_holder(
	mut from: OwnedReadHalf,
	mut output: impl tokio::io::AsyncWrite + Unpin,
	asked: Asked,
) -> anyhow::Result<Option<ExitStatus>> {
	while let Some((tag, payload)) = wire::receive(&mut from).await? {
		match tag {
			wire::OUTPUT => output.write_all(&payload).await?,
			wire::FOREGROUND => {
				let answer = asked.lock().expect("not poisoned").foreground.pop_front();
				let _ = answer
					.context("nobody asked")?
					.send(serde_json::from_slice(&payload)?);
			}
			wire::KEPT => {
				let kept = asked.lock().expect("not poisoned").kept.pop_front();
				let _ = kept.context("nothing was kept")?.send(());
			}
			wire::ENDED => {
				let end: wire::End = serde_json::from_slice(&payload)?;
				output.shutdown().await?;
				return Ok(Some(end.into()));
			}
			other => debug!("a frame {other} that this agent doesn't know"),
		}
	}
	output.shutdown().await?;
	Ok(None)
}

async fn pump(
	holder: UnixStream,
	client: PipeStream,
	frames: mpsc::Receiver<Frame>,
	end: watch::Sender<Option<ExitStatus>>,
) {
	let (from, to) = holder.into_split();
	let (input, output) = tokio::io::split(client);
	let asked = Asked::default();
	let result = tokio::select! {
		result = from_holder(from, output, asked.clone()) => result,
		result = to_holder(to, input, frames, asked) => result.map(|()| None),
	};
	match result {
		Ok(Some(status)) => {
			end.send_replace(Some(status));
		}
		Ok(None) => debug!("the session has another client"),
		Err(e) => debug!("detached from the session: {e:#}"),
	}
}

impl service::Server<BifConfig> for ShellSessions {
	async fn start(&self, _from: Address, spec: SessionSpec) -> Result<Session, Error> {
		let SessionSpec { name, label, shell } = spec;
		place(&name)?;
		let env = shell.env.into_iter();
		let spec = Spec {
			name: name.clone(),
			label,
			program: shell.program,
			args: shell.args,
			env: env.map(|var| (var.key, var.value)).collect(),
			env_clear: shell.env_clear,
			cwd: shell.cwd.map(Into::into),
			term: shell.term,
			cols: shell.cols,
			rows: shell.rows,
		};
		let base: PathBuf = base(KIND).map_err(io_failed)?;
		let failed = |message| StartFailed { message }.into();
		match start(HOLDER, base, &spec).await {
			Ok(Report::Ready(running)) => Ok(session(*running)),
			Ok(Report::Taken) => Err(NameTaken { name }.into()),
			Ok(Report::Failed(message)) => Err(failed(message)),
			Err(e) => Err(failed(format!("{e:#}"))),
		}
	}

	async fn attach(&self, _from: Address, name: String, tunnel: Pipe) -> Result<Attached, Error> {
		let place = place(&name)?;
		let Some(running) = place.running::<Running>().map_err(io_failed)? else {
			return Err(NotRunning { name }.into());
		};
		let failed = |e: anyhow::Error| -> Error {
			AttachFailed {
				message: format!("{e:#}"),
			}
			.into()
		};
		let version = running.version;
		if !session(running).attachable {
			return Err(failed(anyhow::anyhow!(
				"its holder speaks version {version}, and this agent {} to {}",
				wire::OLDEST,
				wire::VERSION
			)));
		}
		let attach = async {
			let mut holder = UnixStream::connect(place.dir().join(SOCKET)).await?;
			let (welcome, screen) = timeout(STEP, welcomed(&mut holder))
				.await
				.context("its holder does not answer")??;
			let client = tunnel.connect().await?;
			anyhow::Ok((holder, client, replay(welcome, screen)))
		};
		let (holder, client, replay) = attach.await.map_err(failed)?;
		let (frames, sent) = mpsc::channel(16);
		let (ended, end) = watch::channel(None);
		tokio::spawn(pump(holder, client, sent, ended));
		Ok(Attached::new(Attachment {
			id: *uuid::Uuid::new_v4().as_bytes(),
			replay: Mutex::new(replay),
			frames,
			end,
		}))
	}

	async fn stop(&self, _from: Address, name: String) -> Result<(), Error> {
		end(&place(&name)?).await.map_err(|e| {
			StopFailed {
				message: format!("{e:#}"),
			}
			.into()
		})
	}

	async fn list(&self, _from: Address) -> Result<Vec<Session>, Error> {
		let base = base(KIND).map_err(io_failed)?;
		let mut sessions = Vec::new();
		for place in Place::all(&base).map_err(io_failed)? {
			if let Some(running) = place.running().map_err(io_failed)? {
				sessions.push(session(running));
			}
		}
		Ok(sessions)
	}
}
