use std::borrow::Cow;
use std::env::VarError;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{anyhow, bail};
use camino::Utf8PathBuf;
use clap::Parser;
use nix::libc;
use nix::sys::termios::{self, SetArg, Termios};
use remowt_client::editor::SshEditor;
use remowt_client::{AgentBundle, Network, Remowt, SshOptions, local_sound};
use remowt_link_shared::editor::serve_editor;
use remowt_link_shared::generated::remowt::pty::ShellSpec;
use remowt_link_shared::generated::remowt::subprocess::EnvVar;
use remowt_ui_prompt::auto::AutoPrompter;
use remowt_ui_prompt::bifrost::serve_prompts;
use remowt_ui_prompt::{PrependSourcePrompter, Prompt, Prompter, Result as PromptResult, Source};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::timeout;
use tracing::{debug, error, info};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
enum Opts {
	/// Connect to remote host with remowt agent.
	Ssh {
		host: String,
		#[arg(long)]
		escalate: bool,
		#[arg(
			long,
			help = "Don't let gpg in the remote shell ask to sign and decrypt with the local keys"
		)]
		no_gpg: bool,
		#[arg(
			long,
			help = "Don't show the windows of applications started in the shell"
		)]
		no_wayland: bool,
		#[arg(
			long,
			help = "Don't play the sound of applications started in the shell"
		)]
		no_sound: bool,
	},
	/// Connect to local host for testing the connectivity.
	Local {
		#[arg(long)]
		escalate: bool,
		#[arg(
			long,
			conflicts_with = "escalate",
			help = "Show the windows of applications started in the shell"
		)]
		wayland: bool,
		#[arg(
			long,
			conflicts_with = "escalate",
			help = "Play the sound of applications started in the shell through the filter for remote hosts"
		)]
		sound: bool,
	},
	/// Copy a file or directory between local paths and/or remote hosts
	/// (`[host:|local:]/path`). Host-to-host copies transfer directly between
	/// agents over a unidirectional pipe bypassing this invoker.
	Rsync { src: String, dst: String },
}

#[derive(Debug, Clone)]
enum AgentTarget {
	Local,
	Ssh(String),
}

#[derive(Debug, Clone)]
enum EndpointSpec {
	LocalFs(Utf8PathBuf),
	Agent {
		target: AgentTarget,
		path: Utf8PathBuf,
	},
}

fn parse_endpoint(raw: &str) -> anyhow::Result<EndpointSpec> {
	if let Some((host, path)) = raw.split_once(':')
		&& !host.is_empty()
		&& !host.contains('/')
	{
		let path = Utf8PathBuf::from(path);
		if !path.is_absolute() {
			bail!("remote path {path:?} must be absolute");
		}
		let target = if host == "local" {
			AgentTarget::Local
		} else {
			AgentTarget::Ssh(host.to_owned())
		};
		return Ok(EndpointSpec::Agent { target, path });
	}
	let path = PathBuf::from(raw);
	let abs = if path.is_absolute() {
		path
	} else {
		std::env::current_dir()?.join(path)
	};
	let utf8 = Utf8PathBuf::try_from(abs).map_err(|p| anyhow!("non-utf8 path: {p:?}"))?;
	Ok(EndpointSpec::LocalFs(utf8))
}

struct LoginPrompter {
	before_shell: AutoPrompter,
	in_shell: AutoPrompter,
	shell_open: Arc<AtomicBool>,
}

impl LoginPrompter {
	fn current(&self) -> &AutoPrompter {
		if self.shell_open.load(Ordering::Relaxed) {
			&self.in_shell
		} else {
			&self.before_shell
		}
	}
}

impl Prompter for LoginPrompter {
	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> PromptResult<u32> {
		self.current().prompt_enum(prompt, variants).await
	}

	async fn prompt_text(&self, prompt: &Prompt, echo: bool) -> PromptResult<String> {
		self.current().prompt_text(prompt, echo).await
	}

	async fn display_text(&self, prompt: &Prompt, error: bool) -> PromptResult<()> {
		self.current().display_text(prompt, error).await
	}
}

async fn connect_agent(
	net: &Network,
	target: &AgentTarget,
	bundle: &AgentBundle,
) -> anyhow::Result<Remowt> {
	match target {
		AgentTarget::Local => Remowt::connect_local_in(net, bundle, "remowt-ssh".to_owned()).await,
		AgentTarget::Ssh(host) => {
			Remowt::connect_in(
				net,
				host,
				bundle,
				"remowt-ssh".to_owned(),
				SshOptions::default(),
			)
			.await
		}
	}
}

async fn run_rsync(bundle: &AgentBundle, src: &str, dst: &str) -> anyhow::Result<()> {
	let src_spec = parse_endpoint(src)?;
	let dst_spec = parse_endpoint(dst)?;
	let net = Network::with_prompter(AutoPrompter::with_terminal().await);
	let synced = sync(&net, bundle, src_spec, dst_spec).await;
	net.close().await;
	synced
}

async fn sync(
	net: &Network,
	bundle: &AgentBundle,
	src_spec: EndpointSpec,
	dst_spec: EndpointSpec,
) -> anyhow::Result<()> {
	match (src_spec, dst_spec) {
		(
			EndpointSpec::Agent {
				target: src_target,
				path: src_path,
			},
			EndpointSpec::Agent {
				target: dst_target,
				path: dst_path,
			},
		) => {
			let src_conn = connect_agent(net, &src_target, bundle).await?;
			let dst_conn = connect_agent(net, &dst_target, bundle).await?;
			let stats = src_conn.sync_to(&src_path, &dst_conn, &dst_path).await?;
			info!(
				"synced {} file(s), {} bytes (host-to-host direct pipe)",
				stats.files, stats.bytes
			);
			if let Ok(report) = src_conn.peer_report(&dst_conn).await
				&& !report.is_empty()
			{
				eprintln!("peer link: {report}");
			}
		}
		(
			EndpointSpec::LocalFs(local_src),
			EndpointSpec::Agent {
				target: dst_target,
				path: dst_path,
			},
		) => {
			let dst_conn = connect_agent(net, &dst_target, bundle).await?;
			let stats = dst_conn.sync_from_local(&local_src, &dst_path).await?;
			eprintln!("uploaded {} file(s), {} bytes", stats.files, stats.bytes);
		}
		(
			EndpointSpec::Agent {
				target: src_target,
				path: src_path,
			},
			EndpointSpec::LocalFs(local_dst),
		) => {
			let src_conn = connect_agent(net, &src_target, bundle).await?;
			let stats = src_conn.sync_to_local(&src_path, &local_dst).await?;
			eprintln!("downloaded {} file(s), {} bytes", stats.files, stats.bytes);
		}
		(EndpointSpec::LocalFs(_), EndpointSpec::LocalFs(_)) => {
			bail!("both source and destination are local paths; prefix with `host:` or `local:`");
		}
	}
	Ok(())
}

fn agents_dir() -> anyhow::Result<PathBuf> {
	std::env::var_os("REMOWT_AGENTS_DIR")
		.map(PathBuf::from)
		.or_else(|| option_env!("REMOWT_AGENTS_DIR").map(PathBuf::from))
		.ok_or_else(|| anyhow!("no remowt-agents bundle"))
}

fn main() -> anyhow::Result<()> {
	remowt_viewer::decoder::serve_if_asked();
	run()
}

#[tokio::main(flavor = "current_thread")]
async fn run() -> anyhow::Result<()> {
	// Log to the journal, not stderr: this is an interactive client that puts
	// the terminal in raw mode, so anything on stderr corrupts the session
	// output. If the journal socket is unavailable, drop logs rather than fall
	// back to stderr.
	if let Ok(journald) = tracing_journald::layer() {
		tracing_subscriber::registry()
			.with(EnvFilter::from_default_env())
			.with(journald.with_syslog_identifier("remowt-ssh".to_owned()))
			.init();
	}
	let opts = Opts::parse();

	let bundle = AgentBundle::from_dir(agents_dir()?)?;
	if let Opts::Rsync { src, dst } = &opts {
		return run_rsync(&bundle, src, dst).await;
	}
	let prompter = AutoPrompter::new().await;
	let login = LoginPrompter {
		before_shell: AutoPrompter::with_terminal().await,
		in_shell: prompter.clone(),
		shell_open: Arc::default(),
	};
	let shell_open = login.shell_open.clone();
	let net = Network::with_prompter(login);
	let ended = session(opts, &bundle, &net, prompter, shell_open).await;
	net.close().await;
	ended
}

async fn session(
	opts: Opts,
	bundle: &AgentBundle,
	net: &Network,
	prompter: AutoPrompter,
	shell_open: Arc<AtomicBool>,
) -> anyhow::Result<()> {
	let (target, escalate) = match &opts {
		Opts::Ssh { host, escalate, .. } => (AgentTarget::Ssh(host.clone()), *escalate),
		Opts::Local { escalate, .. } => (AgentTarget::Local, *escalate),
		Opts::Rsync { .. } => unreachable!(),
	};
	let conn = connect_agent(net, &target, bundle).await?;
	shell_open.store(true, Ordering::Relaxed);
	let forward_gpg = !escalate && matches!(opts, Opts::Ssh { no_gpg: false, .. });
	let host = match &opts {
		Opts::Ssh { host, .. } => host.clone(),
		_ => "local".to_owned(),
	};
	let wayland = !escalate
		&& std::env::var_os("WAYLAND_DISPLAY").is_some()
		&& matches!(
			opts,
			Opts::Ssh {
				no_wayland: false,
				..
			} | Opts::Local { wayland: true, .. }
		);
	let sound = !escalate
		&& matches!(
			opts,
			Opts::Ssh {
				no_sound: false,
				..
			} | Opts::Local { sound: true, .. }
		);
	let rpc = conn.rpc();

	let prompter = PrependSourcePrompter {
		prompter,
		source: match opts {
			Opts::Ssh { host, .. } => vec![Source(Cow::Owned(format!("ssh host: {}", host)))],
			Opts::Local { .. } => vec![],
			Opts::Rsync { .. } => unreachable!(),
		},
		message: String::new(),
		details: vec![],
		request: None,
	};
	serve_prompts(&rpc, prompter.clone());
	if conn.ssh().is_some() {
		serve_editor(&rpc, SshEditor { conn: conn.clone() });
	}

	debug!("entering shell");
	let play = async {
		let server = local_sound()?;
		conn.forward_sound(&server, &host).await
	};
	let (gpg, sound, compositor) = tokio::join!(
		best_effort(forward_gpg, "gpg", conn.forward_gpg(prompter.clone())),
		best_effort(sound, "sound", play),
		best_effort(
			wayland,
			"wayland",
			show_windows(&conn, host.clone(), prompter.clone())
		),
	);
	let mut env: Vec<EnvVar> = gpg
		.iter()
		.map(|gpg| EnvVar {
			key: "PATH".to_owned(),
			value: gpg.path().to_owned(),
		})
		.collect();
	if let Some((display, _)) = &compositor {
		for (key, value) in [
			("WAYLAND_DISPLAY", display.as_str()),
			("XDG_SESSION_TYPE", "wayland"),
		] {
			env.push(EnvVar {
				key: key.to_owned(),
				value: value.to_owned(),
			});
		}
	}
	if let Some(sound) = &sound {
		for (key, value) in sound.environment() {
			env.push(EnvVar {
				key: key.to_owned(),
				value,
			});
		}
	}
	let result = run_shell(&conn, escalate, env).await;
	drop(sound);
	if let Some((_, relay)) = compositor {
		relay.abort();
		let _ = relay.await;
	}
	if let Some(gpg) = gpg {
		gpg.close().await;
	}
	conn.settle().await;
	result?;
	debug!("shell ended");

	Ok(())
}

async fn best_effort<T>(
	wanted: bool,
	what: &str,
	setup: impl Future<Output = anyhow::Result<T>>,
) -> Option<T> {
	if !wanted {
		return None;
	}
	match timeout(SETUP_TIMEOUT, setup).await {
		Ok(Ok(forwarded)) => return Some(forwarded),
		Ok(Err(e)) => error!("{what} is not forwarded: {e:#}"),
		Err(_) => error!("{what} is not forwarded: setup took over {SETUP_TIMEOUT:?}"),
	}
	None
}

async fn show_windows(
	conn: &Remowt,
	host: String,
	prompter: impl Prompter + 'static,
) -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
	let compositor = conn.start_compositor().await?;
	let display = compositor.display.clone();
	let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
	ours.set_nonblocking(true)?;
	let mut ours = tokio::net::UnixStream::from_std(ours)?;
	std::thread::spawn(move || {
		let decoder = remowt_viewer::decoder::command();
		if let Err(e) = remowt_viewer::show(theirs, &host, prompter, decoder) {
			error!("showing the windows of {host} failed: {e:#}");
		}
	});
	let relay = tokio::spawn(async move {
		let mut compositor = compositor;
		if let Err(e) = tokio::io::copy_bidirectional(&mut ours, &mut compositor.windows).await {
			debug!("the windows' connection ended: {e}");
		}
	});
	Ok((display, relay))
}

async fn run_shell(conn: &Remowt, escalate: bool, env: Vec<EnvVar>) -> anyhow::Result<()> {
	let term = match std::env::var("TERM") {
		Ok(v) => v,
		Err(VarError::NotPresent) => "xterm-256color".to_owned(),
		Err(e) => return Err(e.into()),
	};
	let (cols, rows) = term_size().unwrap_or((80, 24));

	let spec = ShellSpec {
		program: None,
		args: vec![],
		env,
		cwd: None,
		term,
		cols,
		rows,
	};
	let shell = conn.open_shell_with(spec, escalate).await?;
	let resizer = shell.resizer();
	let stream = shell.stream;

	let _raw = RawMode::enable();

	if let Ok(mut winch) = signal(SignalKind::window_change()) {
		tokio::spawn(async move {
			while winch.recv().await.is_some() {
				if let Some((cols, rows)) = term_size() {
					let _ = resizer.resize(cols, rows).await;
				}
			}
		});
	}

	let (mut from_remote, mut to_remote) = tokio::io::split(stream);
	let mut stdin = AsyncStdin::new()?;
	let mut stdout: Pin<Box<dyn AsyncWrite + Send>> = match AsyncStdout::new() {
		Ok(stdout) => Box::pin(stdout),
		Err(e) if e.raw_os_error() == Some(libc::EPERM) => Box::pin(tokio::io::stdout()),
		Err(e) => return Err(e.into()),
	};

	tokio::select! {
		r = tokio::io::copy(&mut from_remote, &mut stdout) => { r?; }
		_ = tokio::io::copy(&mut stdin, &mut to_remote) => {}
	}

	Ok(())
}

struct AsyncStdin {
	fd: AsyncFd<RawFd>,
	original_flags: i32,
}

impl AsyncStdin {
	fn new() -> io::Result<Self> {
		let raw = libc::STDIN_FILENO;
		// SAFETY: F_GETFL/F_SETFL round-trip on a valid fd.
		let original_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
		if original_flags < 0 {
			return Err(io::Error::last_os_error());
		}
		if unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } < 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(Self {
			fd: AsyncFd::new(raw)?,
			original_flags,
		})
	}
}

impl Drop for AsyncStdin {
	fn drop(&mut self) {
		// SAFETY: restoring the flags we saved on a valid fd.
		unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFL, self.original_flags) };
	}
}

impl AsyncRead for AsyncStdin {
	fn poll_read(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		loop {
			let mut guard = match this.fd.poll_read_ready(cx) {
				Poll::Ready(Ok(g)) => g,
				Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
				Poll::Pending => return Poll::Pending,
			};
			let unfilled = buf.initialize_unfilled();
			let res = guard.try_io(|inner| {
				let fd = *inner.get_ref();
				// SAFETY: writing into `unfilled`'s own backing storage.
				let n = unsafe { libc::read(fd, unfilled.as_mut_ptr().cast(), unfilled.len()) };
				if n < 0 {
					Err(io::Error::last_os_error())
				} else {
					Ok(n as usize)
				}
			});
			match res {
				Ok(Ok(n)) => {
					buf.advance(n);
					return Poll::Ready(Ok(()));
				}
				Ok(Err(e)) => return Poll::Ready(Err(e)),
				Err(_would_block) => continue,
			}
		}
	}
}

struct AsyncStdout {
	fd: AsyncFd<RawFd>,
	original_flags: i32,
}

impl AsyncStdout {
	fn new() -> io::Result<Self> {
		let raw = libc::STDOUT_FILENO;
		let original_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
		if original_flags < 0 {
			return Err(io::Error::last_os_error());
		}
		if unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } < 0 {
			return Err(io::Error::last_os_error());
		}
		match AsyncFd::new(raw) {
			Ok(fd) => Ok(Self { fd, original_flags }),
			Err(e) => {
				unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags) };
				Err(e)
			}
		}
	}
}

impl Drop for AsyncStdout {
	fn drop(&mut self) {
		unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, self.original_flags) };
	}
}

impl AsyncWrite for AsyncStdout {
	fn poll_write(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<io::Result<usize>> {
		let this = self.get_mut();
		loop {
			let mut guard = match this.fd.poll_write_ready(cx) {
				Poll::Ready(Ok(g)) => g,
				Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
				Poll::Pending => return Poll::Pending,
			};
			let res = guard.try_io(|inner| {
				let n = unsafe { libc::write(*inner.get_ref(), buf.as_ptr().cast(), buf.len()) };
				if n < 0 {
					Err(io::Error::last_os_error())
				} else {
					Ok(n as usize)
				}
			});
			match res {
				Ok(r) => return Poll::Ready(r),
				Err(_would_block) => continue,
			}
		}
	}
	fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}
	fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}
}

fn term_size() -> Option<(u16, u16)> {
	let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
	let rc = unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut ws) };
	if rc != 0 || ws.ws_col == 0 {
		None
	} else {
		Some((ws.ws_col, ws.ws_row))
	}
}

struct RawMode {
	original: Termios,
}

impl RawMode {
	fn enable() -> Option<Self> {
		let stdin = std::io::stdin();
		// SAFETY: trivial libc call on a borrowed fd.
		if unsafe { libc::isatty(stdin.as_raw_fd()) } != 1 {
			return None;
		}
		let original = termios::tcgetattr(&stdin).ok()?;
		let mut raw = original.clone();
		termios::cfmakeraw(&mut raw);
		termios::tcsetattr(&stdin, SetArg::TCSANOW, &raw).ok()?;
		Some(Self { original })
	}
}

impl Drop for RawMode {
	fn drop(&mut self) {
		let _ = termios::tcsetattr(std::io::stdin(), SetArg::TCSANOW, &self.original);
	}
}
