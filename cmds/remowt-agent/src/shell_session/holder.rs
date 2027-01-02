use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use nix::unistd::{dup2_stderr, setsid};
use remowt_endpoints::pty::{self, AsyncPty, Error as PtyError, OwnShell, Resizer, ShellSpec};
use remowt_endpoints::subprocess::EnvVar;
use remowt_link_shared::socket;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, WriteHalf};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use super::log::{Log, Next};
use super::wire::{self, Front, Hello};
use super::{KIND, SOCKET};
use crate::compositor::place::{Held, Place};
use crate::compositor::supervisor::{Report, end_leftovers, own_scope, report, told};

const LAST_WORDS: Duration = Duration::from_secs(5);
const STEP: Duration = Duration::from_secs(10);
const BUFFER: usize = 64 << 10;

#[derive(Serialize, Deserialize)]
pub struct Spec {
	pub name: String,
	pub label: String,
	pub program: Option<String>,
	pub args: Vec<String>,
	pub env: Vec<(String, String)>,
	pub env_clear: bool,
	pub cwd: Option<String>,
	pub term: String,
	pub cols: u16,
	pub rows: u16,
}

#[derive(Serialize, Deserialize)]
pub struct Running {
	pid: i32,
	pub name: String,
	pub label: String,
	pub program: String,
	pub unit: Option<String>,
	pub version: u32,
}

impl Held for Running {
	fn pid(&self) -> i32 {
		self.pid
	}
}

pub async fn hold(base: PathBuf) -> anyhow::Result<()> {
	if let Err(e) = start(base).await {
		report(&Report::<Running>::Failed(format!("{e:#}")));
		return Err(e);
	}
	Ok(())
}

async fn start(base: PathBuf) -> anyhow::Result<()> {
	setsid().context("leaving the agent's session")?;
	let spec: Spec = told()?;
	let name = spec.name.clone();
	let place = Place::new(base, &name).map_err(|e| anyhow!(e))?;
	let Some(lock) = place.take().context("locking the session")? else {
		report(&Report::<Running>::Taken);
		return Ok(());
	};
	let stop = signal(SignalKind::terminate())?;
	place.fresh_dir()?;
	dup2_stderr(File::create(place.log())?)?;
	let unit = own_scope(KIND, &name).await;
	let held = open(&place, spec, unit.clone(), stop).await;
	place.withdraw();
	end_leftovers(unit.as_deref()).await;
	place.clear()?;
	place.release(lock)?;
	held
}

async fn open(place: &Place, spec: Spec, unit: Option<String>, stop: Signal) -> anyhow::Result<()> {
	let clients = socket::bind(&place.dir().join(SOCKET))?;
	let log = Log::new(spec.cols, spec.rows);
	let env = spec.env.into_iter();
	let shell = pty::spawn(ShellSpec {
		program: spec.program,
		args: spec.args,
		env: env.map(|(key, value)| EnvVar { key, value }).collect(),
		env_clear: spec.env_clear,
		cwd: spec.cwd.map(Into::into),
		term: spec.term,
		cols: spec.cols,
		rows: spec.rows,
	})
	.await
	.map_err(|e| match e {
		PtyError::SpawnFailed(e) => anyhow!(e.message),
		e => anyhow!(e.to_string()),
	})?;
	let running = Running {
		pid: std::process::id() as i32,
		name: spec.name,
		label: spec.label,
		program: shell.program.clone(),
		unit,
		version: wire::VERSION,
	};
	place.announce(&running)?;
	report(&Report::Ready(Box::new(running)));
	serve(shell, log, clients, stop).await;
	Ok(())
}

struct Kept {
	log: Mutex<Log>,
	changed: watch::Sender<()>,
}

impl Kept {
	fn with<T>(&self, change: impl FnOnce(&mut Log) -> T) -> T {
		let result = change(&mut self.log.lock().expect("not poisoned"));
		self.changed.send_replace(());
		result
	}
}

async fn serve(shell: OwnShell, log: Log, clients: UnixListener, mut stop: Signal) {
	let OwnShell {
		output,
		input,
		resizer,
		process,
		..
	} = shell;
	let held = Arc::new(Kept {
		log: Mutex::new(log),
		changed: watch::Sender::new(()),
	});
	let (typed, keys) = mpsc::channel(64);
	tokio::spawn(feed(input, keys));
	let mut reading = tokio::spawn(read(output, held.clone()));
	let mut client: Option<JoinHandle<()>> = None;
	loop {
		tokio::select! {
			accepted = clients.accept() => match accepted {
				Ok((stream, _)) => {
					if let Some(before) = client.take() {
						before.abort();
					}
					let served = attend(stream, held.clone(), resizer.clone(), typed.clone());
					client = Some(tokio::spawn(served));
				}
				Err(e) => warn!("a client could not connect: {e}"),
			},
			_ = stop.recv() => {
				debug!("stopping");
				break;
			}
			_ = &mut reading => break,
		}
	}
	let status = process.end().await;
	if !reading.is_finished() {
		let _ = timeout(LAST_WORDS, reading).await;
	}
	info!(?status, "the shell ended");
	held.with(|log| log.ended = Some(status.into()));
	if let Some(client) = client {
		let _ = timeout(LAST_WORDS, client).await;
	}
}

enum Answer {
	Foreground(Front),
	Kept,
}

impl Answer {
	async fn send(self, to: &mut OwnedWriteHalf) -> std::io::Result<()> {
		match self {
			Self::Foreground(front) => wire::send_json(to, wire::FOREGROUND, &front).await,
			Self::Kept => wire::send(to, wire::KEPT, &[]).await,
		}
	}
}

async fn read(mut output: impl AsyncRead + Unpin, held: Arc<Kept>) {
	let mut changed = held.changed.subscribe();
	let mut buffer = vec![0; BUFFER];
	loop {
		while held.log.lock().expect("not poisoned").is_full() {
			if changed.changed().await.is_err() {
				return;
			}
		}
		match output.read(&mut buffer).await {
			Ok(0) => return,
			Ok(n) => held.with(|log| log.push(&buffer[..n])),
			Err(e) => {
				warn!("the shell's output ended: {e}");
				return;
			}
		}
	}
}

async fn feed(mut input: WriteHalf<AsyncPty>, mut keys: mpsc::Receiver<Vec<u8>>) {
	while let Some(keys) = keys.recv().await {
		if let Err(e) = input.write_all(&keys).await {
			debug!("the shell takes no input: {e}");
			return;
		}
	}
}

async fn attend(
	stream: UnixStream,
	held: Arc<Kept>,
	resizer: Arc<Resizer>,
	typed: mpsc::Sender<Vec<u8>>,
) {
	let (mut rx, tx) = stream.into_split();
	match timeout(STEP, hello(&mut rx)).await {
		Ok(Ok(())) => {}
		Ok(Err(e)) => return warn!("a client was refused: {e:#}"),
		Err(_) => return warn!("a client did not say hello"),
	}
	let (answers, asked) = mpsc::channel(16);
	let changed = held.changed.subscribe();
	let (id, welcome, screen) = held.with(Log::attach);
	let ended = tokio::select! {
		ended = tell(tx, id, welcome, screen, &held, changed, asked) => ended,
		ended = listen(rx, &held, &resizer, &typed, answers) => ended,
	};
	held.with(|log| log.detach(id));
	if let Err(e) = ended {
		debug!("a client is gone: {e:#}");
	}
}

async fn hello(from: &mut OwnedReadHalf) -> anyhow::Result<()> {
	let (tag, hello) = wire::receive(from).await?.context("it left at once")?;
	anyhow::ensure!(tag == wire::HELLO, "it began with {tag}");
	let Hello { version } = serde_json::from_slice(&hello)?;
	debug!(version, "a client came");
	Ok(())
}

async fn tell(
	mut to: OwnedWriteHalf,
	id: u64,
	welcome: wire::Welcome,
	screen: Option<Vec<u8>>,
	held: &Kept,
	mut changed: watch::Receiver<()>,
	mut answers: mpsc::Receiver<Answer>,
) -> anyhow::Result<()> {
	wire::send_json(&mut to, wire::WELCOME, &welcome).await?;
	if let Some(screen) = screen {
		wire::send(&mut to, wire::SCREEN, &[&screen]).await?;
	}
	loop {
		while let Ok(answer) = answers.try_recv() {
			answer.send(&mut to).await?;
		}
		let next = held.log.lock().expect("not poisoned").next(id);
		match next {
			Next::Output(output) => {
				held.changed.send_replace(());
				wire::send(&mut to, wire::OUTPUT, &[&output]).await?;
				continue;
			}
			Next::Ended(end) => {
				wire::send_json(&mut to, wire::ENDED, &end).await?;
				to.shutdown().await?;
				return Ok(());
			}
			Next::Replaced => return Ok(()),
			Next::Nothing => {}
		}
		tokio::select! {
			result = changed.changed() => result?,
			Some(answer) = answers.recv() => answer.send(&mut to).await?,
		}
	}
}

async fn listen(
	mut from: OwnedReadHalf,
	held: &Kept,
	resizer: &Resizer,
	typed: &mpsc::Sender<Vec<u8>>,
	answers: mpsc::Sender<Answer>,
) -> anyhow::Result<()> {
	while let Some((tag, payload)) = wire::receive(&mut from).await? {
		match tag {
			wire::INPUT => {
				let _ = typed.send(payload).await;
			}
			wire::RESIZE => {
				let wire::Size { cols, rows, .. } = serde_json::from_slice(&payload)?;
				resizer.resize::<PtyError>(cols, rows)?;
				held.with(|log| log.resized(cols, rows));
			}
			wire::KEEP => {
				let (size, data) = wire::parsed_screen(&payload).context("a short screen")?;
				held.with(|log| log.keep(size, data.to_vec()));
				answers.send(Answer::Kept).await?;
			}
			wire::ASK_FOREGROUND => {
				let front = resizer.foreground();
				let front = Front {
					program: front.program,
					cwd: front.cwd.map(Into::into),
				};
				answers.send(Answer::Foreground(front)).await?;
			}
			other => debug!("a frame {other} that this holder doesn't know"),
		}
	}
	Ok(())
}
