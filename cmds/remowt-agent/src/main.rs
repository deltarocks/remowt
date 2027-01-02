use std::io::{self, IsTerminal as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use bifrostlink::Rpc;
use clap::Parser;
#[cfg(any(target_os = "linux", target_os = "android", windows))]
use remowt_endpoints::pty::Pty;
use remowt_endpoints::{
	ChildEnv,
	forward::Forward,
	fs::Fs,
	iroh_tunnel::IrohTunnel,
	subprocess::{Detached, Linked},
};
#[cfg(unix)]
use remowt_endpoints::{nix_daemon::NixDaemon, systemd::Systemd};
#[cfg(target_os = "linux")]
use remowt_link_shared::generated::remowt::compositor::service::Server as _;
#[cfg(target_os = "linux")]
use remowt_link_shared::generated::remowt::elevation::service::Server as _;
#[cfg(any(target_os = "linux", target_os = "android", windows))]
use remowt_link_shared::generated::remowt::pty::service::Server as _;
#[cfg(any(target_os = "linux", target_os = "android"))]
use remowt_link_shared::generated::remowt::shell_session::service::Server as _;
#[cfg(target_os = "linux")]
use remowt_link_shared::generated::remowt::system_bus::service::Server as _;
use remowt_link_shared::generated::remowt::{
	forward::service::Server as _, fs::service::Server as _, guest::service::Server as _,
	iroh_tunnel::service::Server as _, subprocess::detached::Server as _,
	subprocess::linked::Server as _,
};
#[cfg(unix)]
use remowt_link_shared::generated::remowt::{
	nix_daemon::service::Server as _, systemd::service::Server as _,
};
use remowt_link_shared::iroh_tunnel::{DatagramHub, TunnelDialer};
use remowt_link_shared::link::{self, PublicKey, key_from_hex, trusted};
use remowt_link_shared::pipe;
use remowt_link_shared::port::watched_port;
use remowt_link_shared::{Address, BifConfig, ConnId};
use tokio::runtime::Builder;
use tracing::debug;

#[cfg(unix)]
pub mod askpass;
#[cfg(target_os = "linux")]
mod compositor;
#[cfg(unix)]
pub mod editor;
#[cfg(target_os = "linux")]
mod elevation;
#[cfg(target_os = "linux")]
mod guest;
#[cfg(any(windows, test))]
mod guestfs;
#[cfg(unix)]
pub mod helper;
#[cfg(target_os = "linux")]
mod pkexec;
#[cfg(any(windows, test))]
mod service;
mod share;
mod share_layout;
#[cfg(any(windows, test))]
mod share_watch;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod shell_session;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod supervised;
#[cfg(target_os = "linux")]
mod system_bus;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[derive(Parser)]
enum Opts {
	#[cfg(unix)]
	AskPass { prompt: String, description: String },
	#[cfg(unix)]
	Editor {
		/// Argument to nvim
		path: String,
	},
	#[cfg(unix)]
	/// Expose a remote TCP/UDP address on the local (User) machine, printing the local port.
	Forward {
		/// Protocol: `tcp` (ssh or iroh) or `udp` (iroh-only).
		proto: ForwardProto,
		/// Remote socket address to expose locally, e.g. `127.0.0.1:8080`.
		addr: String,
	},
	RealAgent {
		#[arg(long, required_unless_present_any = ["serial", "vsock", "pipe"])]
		id: Option<ConnId>,
		#[arg(long)]
		path: Option<PathBuf>,
		/// Listen for the client on a unix socket instead of serving stdio,
		/// surviving client disconnects. Prints the key of the agent when it listens.
		#[arg(long, conflicts_with = "path", requires = "client_key")]
		listen: Option<PathBuf>,
		#[arg(long)]
		client_key: Option<String>,
		#[arg(
			long,
			default_value_t = 60,
			help = "Seconds that shells, linked processes and the like of a client on --listen wait for it to come back"
		)]
		grace: u64,
		#[arg(
			long,
			conflicts_with_all = ["path", "listen"],
			help = "Serve the link on a virtio-serial port, by name or device path, across host reconnects"
		)]
		serial: Option<String>,
		#[arg(
			long,
			conflicts_with_all = ["path", "listen", "serial"],
			help = "Serve the link to the VM host on a vsock port, across host reconnects"
		)]
		vsock: Option<u32>,
		#[arg(
			long,
			conflicts_with_all = ["path", "listen", "serial", "vsock"],
			help = "Serve the link on the Windows named pipe \\\\.\\pipe\\<name>, across host reconnects"
		)]
		pipe: Option<String>,
		/// Expect own address to be AgentPrivileged, skip installing polkit agent
		#[arg(long)]
		privileged: bool,
		#[arg(long)]
		local: bool,
		#[arg(
			long,
			conflicts_with_all = ["privileged", "local"],
			help = "Answer polkit for the whole login session that the agent runs in, which has to be opened for it, as by ssh"
		)]
		login_session: bool,
	},
	#[cfg(unix)]
	LocalAgent,
	#[cfg(target_os = "linux")]
	#[command(
		about = "Run applications without a screen, and show their windows to remowt-ssh or over VNC"
	)]
	Compositor(remowt_compositor::Opts),
	#[cfg(target_os = "linux")]
	#[command(name = compositor::SUPERVISOR, hide = true)]
	CompositorSession { base: PathBuf },
	#[cfg(target_os = "linux")]
	#[command(name = system_bus::SUPERVISOR, hide = true)]
	SystemBusSession { base: PathBuf },
	#[cfg(any(target_os = "linux", target_os = "android"))]
	#[command(name = shell_session::HOLDER, hide = true)]
	ShellSession { base: PathBuf },
	#[cfg(target_os = "linux")]
	#[command(name = system_bus::RELAY, hide = true)]
	SystemBusRelay { bus: PathBuf },
	#[cfg(any(target_os = "linux", target_os = "android"))]
	#[command(name = remowt_endpoints::pty::GUARD, hide = true)]
	PtyGuard {
		tty: i32,
		#[arg(last = true, required = true)]
		command: Vec<std::ffi::OsString>,
	},
	#[cfg(windows)]
	#[command(
		about = "Install, remove or run the agent as the Windows service remowt-agent, running as SYSTEM"
	)]
	Service {
		#[command(subcommand)]
		command: ServiceCommand,
	},
	#[cfg(windows)]
	#[command(
		about = "Let bindflt onto the Dev Drive with this letter, printing the volume state as JSON; a change needs a restart"
	)]
	PrepareVolume {
		#[arg(long)]
		drive: char,
	},
	#[cfg(windows)]
	#[command(
		about = "Remove a share layout's bind links, printing whether there were any as JSON; the service makes them again while it keeps the layout"
	)]
	RemoveLayout {
		#[arg(long)]
		root: PathBuf,
		#[arg(long)]
		backing: PathBuf,
		#[arg(long = "owned")]
		owned: Vec<String>,
	},
	#[cfg(windows)]
	#[command(
		about = "Cancel this session's connection to an SMB share, as the service cancels its own"
	)]
	UnmapShare {
		#[arg(long)]
		server: String,
		#[arg(long)]
		share: String,
		#[arg(long, default_value_t = 445)]
		port: u16,
		#[arg(long)]
		user: String,
	},
}

#[cfg(windows)]
#[derive(clap::Subcommand)]
enum ServiceCommand {
	#[command(
		about = "Install the service, started with Windows and again after a failure, and start it"
	)]
	Install(service::ServiceArgs),
	#[command(about = "Stop and remove the service")]
	Uninstall,
	#[command(about = "Run as the service; the service control manager starts this")]
	Run(service::ServiceArgs),
}

#[cfg(unix)]
#[derive(Clone, Copy, clap::ValueEnum)]
enum ForwardProto {
	Tcp,
	Udp,
}

enum Transport {
	Stdio,
	#[cfg_attr(not(unix), allow(dead_code))]
	Path(PathBuf),
	#[cfg_attr(not(unix), allow(dead_code))]
	Listen(PathBuf, PublicKey, Duration),
	#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
	Serial(String),
	#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
	Vsock(u32),
	#[cfg_attr(not(windows), allow(dead_code))]
	Pipe(String),
}

impl Transport {
	fn flag(&self) -> &'static str {
		match self {
			Transport::Stdio => "stdio",
			Transport::Path(_) => "--path",
			Transport::Listen(..) => "--listen",
			Transport::Serial(_) => "--serial",
			Transport::Vsock(_) => "--vsock",
			Transport::Pipe(_) => "--pipe",
		}
	}
}

fn main() -> anyhow::Result<()> {
	#[cfg(target_os = "linux")]
	if pkexec::is_asked_for() {
		std::process::exit(pkexec::run());
	}
	let opts = Opts::parse();
	#[cfg(windows)]
	let log = match &opts {
		Opts::Service {
			command: ServiceCommand::Run(args),
		} => args.log.clone(),
		_ => None,
	};
	#[cfg(not(windows))]
	let log: Option<PathBuf> = None;
	match log {
		Some(log) => {
			let file = std::fs::OpenOptions::new()
				.create(true)
				.append(true)
				.open(&log)?;
			tracing_subscriber::fmt()
				.with_writer(std::sync::Mutex::new(file))
				.with_ansi(false)
				.log_internal_errors(false)
				.init();
		}
		None => tracing_subscriber::fmt()
			.with_writer(io::stderr)
			.with_ansi(io::stderr().is_terminal())
			.without_time()
			.log_internal_errors(false)
			.init(),
	}
	#[cfg(unix)]
	unix::raise_nofile_limit();

	let runtime = Builder::new_current_thread().enable_all().build()?;

	match opts {
		#[cfg(unix)]
		Opts::AskPass {
			prompt,
			description,
		} => runtime.block_on(askpass::ask(&prompt, description)),
		#[cfg(unix)]
		Opts::LocalAgent => runtime.block_on(unix::main_real()),
		#[cfg(target_os = "linux")]
		Opts::Compositor(opts) => remowt_compositor::run(&opts),
		#[cfg(target_os = "linux")]
		Opts::CompositorSession { base } => runtime.block_on(compositor::supervise(base)),
		#[cfg(target_os = "linux")]
		Opts::SystemBusSession { base } => runtime.block_on(system_bus::supervise(base)),
		#[cfg(any(target_os = "linux", target_os = "android"))]
		Opts::ShellSession { base } => runtime.block_on(shell_session::hold(base)),
		#[cfg(target_os = "linux")]
		Opts::SystemBusRelay { bus } => system_bus::relay(&bus),
		#[cfg(any(target_os = "linux", target_os = "android"))]
		Opts::PtyGuard { tty, command } => remowt_endpoints::pty::guard(tty, command),
		#[cfg(windows)]
		Opts::Service { command } => match command {
			ServiceCommand::Install(args) => windows::install_service(&args),
			ServiceCommand::Uninstall => windows::uninstall_service(),
			ServiceCommand::Run(args) => windows::run_service(args),
		},
		#[cfg(windows)]
		Opts::PrepareVolume { drive } => {
			println!(
				"{}",
				serde_json::to_string(&remowt_guestfs::volume::prepare(drive)?)?
			);
			Ok(())
		}
		#[cfg(windows)]
		Opts::RemoveLayout {
			root,
			backing,
			owned,
		} => {
			let layout = remowt_guestfs::layout::Layout {
				root,
				backing,
				owned,
				local: None,
			};
			let removed = remowt_guestfs::layout::remove(&layout)?;
			println!("{}", serde_json::json!({ "removed": removed }));
			Ok(())
		}
		#[cfg(windows)]
		Opts::UnmapShare {
			server,
			share,
			port,
			user,
		} => {
			remowt_guestfs::share::unmap(&remowt_guestfs::share::ShareSpec {
				server,
				share,
				port,
				user,
				secret: String::new(),
				mount: None,
			})?;
			println!("{}", serde_json::json!({ "unmapped": true }));
			Ok(())
		}
		#[cfg(unix)]
		Opts::Editor { path } => runtime.block_on(editor::edit(path)),
		#[cfg(unix)]
		Opts::Forward { proto, addr } => {
			runtime.block_on(editor::forward(matches!(proto, ForwardProto::Udp), addr))
		}
		Opts::RealAgent {
			id,
			path,
			listen,
			client_key,
			grace,
			serial,
			vsock,
			pipe,
			privileged,
			local,
			login_session,
		} => {
			let transport = match (path, listen, serial, vsock, pipe) {
				(Some(path), ..) => Transport::Path(path),
				(None, Some(listen), ..) => Transport::Listen(
					listen,
					key_from_hex(&client_key.unwrap_or_default())?,
					Duration::from_secs(grace),
				),
				(None, None, Some(serial), ..) => Transport::Serial(serial),
				(None, None, None, Some(port), _) => Transport::Vsock(port),
				(None, None, None, None, Some(pipe)) => Transport::Pipe(pipe),
				(None, None, None, None, None) => Transport::Stdio,
			};
			runtime.block_on(main_real_agent(
				id.unwrap_or_else(ConnId::generate),
				transport,
				privileged,
				local,
				login_session,
				None,
			))
		}
	}
}

async fn link_client(rpc: &Rpc<BifConfig>, port: bifrostlink::Port) -> anyhow::Result<()> {
	let link = link::accept(port, &trusted(), &rpc.me(), &Address::User)
		.await
		.context("linking to the client")?;
	rpc.add_link(link, bifrostlink::Rtt(0))?;
	Ok(())
}

async fn main_real_agent(
	id: ConnId,
	transport: Transport,
	privileged: bool,
	local: bool,
	login_session: bool,
	share: Option<Arc<share::ShareState>>,
) -> anyhow::Result<()> {
	let address = if privileged {
		Address::AgentPrivileged(id)
	} else {
		Address::Agent(id)
	};
	let rpc = Rpc::<BifConfig>::new(address);
	match &transport {
		#[cfg(unix)]
		Transport::Listen(_, _, grace) => {
			rpc.set_cap_grace(*grace);
			rpc.set_pipe_grace(*grace);
		}
		_ => rpc.set_cap_grace(Duration::ZERO),
	}

	let hub = DatagramHub::new(&rpc);
	let carriers = Arc::new(pipe::IrohCarriers::default());
	rpc.add_pipe_carrier(pipe::IROH, pipe::IROH_RANK, carriers.clone());
	let router = hub.router(Address::User);
	let dialer = Arc::new(TunnelDialer::new(router.clone()));
	carriers.add(Address::User, &dialer);
	#[cfg(target_os = "linux")]
	let child_env = {
		let bus = Arc::new(system_bus::SystemBus::new(&rpc));
		system_bus::Endpoints(bus.clone()).register_endpoints(&rpc);
		if nix::unistd::getuid().is_root() {
			ChildEnv::default()
		} else {
			ChildEnv::new(move || {
				let bus = bus.clone();
				async move { bus.child_env().await }
			})
		}
	};
	#[cfg(not(target_os = "linux"))]
	let child_env = ChildEnv::default();
	Fs::new().register_endpoints(&rpc);
	#[cfg(unix)]
	Systemd.register_endpoints(&rpc);
	#[cfg(any(target_os = "linux", target_os = "android", windows))]
	Pty::new(child_env.clone()).register_endpoints(&rpc);
	#[cfg(target_os = "linux")]
	compositor::Compositor.register_endpoints(&rpc);
	#[cfg(any(target_os = "linux", target_os = "android"))]
	shell_session::ShellSessions.register_endpoints(&rpc);
	#[cfg(target_os = "linux")]
	let elevation = {
		use elevation::{Elevation, Endpoints, Role};
		let role = match (privileged, local, login_session) {
			(true, ..) => Role::Privileged,
			(_, true, _) => Role::Local,
			(.., true) => Role::LoginSession,
			_ => Role::Process,
		};
		let elevation = Arc::new(Elevation::new(&rpc, role));
		Endpoints(elevation.clone()).register_endpoints(&rpc);
		elevation
	};
	#[cfg(not(target_os = "linux"))]
	let _ = (local, login_session);
	Linked::new(child_env).register_endpoints(&rpc);
	Detached::new().register_endpoints(&rpc);
	#[cfg(unix)]
	NixDaemon::new().register_endpoints(&rpc);
	let tunnel = IrohTunnel::new(dialer, hub, carriers, &rpc);
	tunnel.clone().register_endpoints(&rpc);
	Forward::new(router).register_endpoints(&rpc);
	share::Guest(share).register_endpoints(&rpc);

	remowt_plugin::host::serve(&rpc);

	let served = serve_client(
		rpc,
		transport,
		#[cfg(target_os = "linux")]
		&elevation,
	)
	.await;
	tunnel.close().await;
	served
}

async fn serve_client(
	rpc: Rpc<BifConfig>,
	transport: Transport,
	#[cfg(target_os = "linux")] elevation: &elevation::Elevation,
) -> anyhow::Result<()> {
	#[cfg(unix)]
	let helpers = unix::helpers().await?;

	let mut stdio_closed = None;
	match &transport {
		Transport::Stdio => {
			let (port, closed) = watched_port(tokio::io::stdin(), tokio::io::stdout());
			stdio_closed = Some(closed);
			link_client(&rpc, port).await?;
		}
		#[cfg(unix)]
		Transport::Path(path) => {
			let (reader, writer) = tokio::net::UnixStream::connect(path).await?.into_split();
			let (port, _) = watched_port(reader, writer);
			link_client(&rpc, port).await?;
		}
		_ => {}
	}

	#[cfg(unix)]
	let _keep_alive = unix::serve_extras(&rpc, helpers).await?;
	#[cfg(target_os = "linux")]
	elevation.answer().await;

	match transport {
		Transport::Stdio => {
			if let Some(closed) = stdio_closed {
				let _ = closed.await;
				rpc.remove_direct(Address::User);
				debug!("client link closed, exiting");
			}
			Ok(())
		}
		#[cfg(unix)]
		Transport::Path(_) => std::future::pending().await,
		#[cfg(unix)]
		Transport::Listen(path, client_key, _) => unix::serve_client_socket(rpc, path, client_key).await,
		#[cfg(target_os = "linux")]
		Transport::Serial(name) => guest::serve_serial(&rpc, &name).await,
		#[cfg(target_os = "linux")]
		Transport::Vsock(port) => guest::serve_vsock(&rpc, port).await,
		#[cfg(windows)]
		Transport::Serial(name) => windows::serve_serial(&rpc, &name).await,
		#[cfg(windows)]
		Transport::Pipe(name) => windows::serve_pipe(&rpc, &name).await,
		other => bail!("{} is not supported on this system", other.flag()),
	}
}
