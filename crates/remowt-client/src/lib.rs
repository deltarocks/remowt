use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use bifrostlink::hello::{Link, Methods};
use bifrostlink::{Remote, Resource, Rpc, Rtt};
use camino::{Utf8Path, Utf8PathBuf};
use remowt_endpoints::fs::{FsClient, TempDir as TempDirHandle};
use remowt_link_shared::generated::remowt::elevation::service as elevation;
use remowt_link_shared::iroh_tunnel::{
	DatagramHub, DatagramRouter, Endpoints, IrohEndpointAddr, OwnedEndpoint, TunnelDialer,
};
use remowt_link_shared::link::{
	self, Initiator, KeyPair, PublicKey, key_from_hex, key_to_hex, read_key,
};
use remowt_link_shared::pipe;
pub use remowt_link_shared::pipe::{
	Pipe, PipeAccept, PipeReadAccept, PipeReadStream, PipeReader, PipeStream, PipeWriteAccept,
	PipeWriteStream, PipeWriter,
};
use remowt_link_shared::plugin::PluginEndpointsClient;
use remowt_link_shared::port::{child_port, watched_port};
use remowt_link_shared::{Address, BifConfig, ConnId, socket};
use remowt_ui_prompt::Prompter;
use russh::Channel;
use russh::client::{ChannelOpenHandle, Config, Handle, Handler, Msg, Session, connect};
use russh::keys::PublicKeyOrCertificate;
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::{
	fs,
	io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
};
use tracing::{Instrument as _, debug, error, info, trace, warn};
use uuid::Uuid;

pub mod editor;
#[cfg(all(test, target_os = "linux"))]
mod endpoint_tests;
mod expose;
mod forwarded;
mod gpg;
mod known_hosts;
mod login;
mod outage;
#[cfg(all(test, target_os = "linux"))]
mod reconnect_tests;
mod rsync;
mod shell;
mod sound;
mod ssh_exec;
mod subprocess;
#[cfg(all(test, target_os = "linux"))]
mod testing;
mod windows;
mod write;

use self::known_hosts::Trust;
use self::login::{Asker, Login, Unlocked};
use self::ssh_exec::SshExecChild;
pub use self::subprocess::{
	DetachedOptions, RemowtChild, RemowtDetached, SpawnOptions, StderrMode, StdioMode,
};
pub use expose::ExposedUnix;
pub use forwarded::{RemowtListener, RemowtStream};
pub use gpg::ForwardedGpg;
pub use rsync::SyncStats;
pub use shell::{RemowtShell, RemowtShellResizer, RemowtShellWaiter};
pub use sound::{ForwardedSound, local_sound};
pub use windows::RemoteCompositor;
pub use write::WriteOptions;

type Subs = Arc<Mutex<HashMap<Utf8PathBuf, oneshot::Sender<Channel<Msg>>>>>;

fn sh_quote(s: impl AsRef<str>) -> String {
	format!("'{}'", s.as_ref().replace('\'', "'\\''"))
}

const SUDO: &str = "sudo";

const IROH_SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_REDIALS: usize = 2;
const SSH_WINDOW: u32 = 16 << 20;
const AGENT_START_TIMEOUT: Duration = Duration::from_secs(15);
const PRIVILEGED_POLL: Duration = Duration::from_millis(150);
/// Has to leave several attempts within the time that the agent waits for its client.
const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(5);
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE: Duration = Duration::from_secs(5);
const MISSED_KEEPALIVES: usize = 3;

pub struct AgentBundle {
	dir: PathBuf,
	hashes: HashMap<String, String>,
}

impl AgentBundle {
	pub fn from_dir(dir: impl Into<PathBuf>) -> Result<Self> {
		let dir = dir.into();
		let hashes_path = dir.join("hashes");
		let raw = std::fs::read_to_string(&hashes_path)
			.with_context(|| format!("reading agent hashes at {}", hashes_path.display()))?;
		let mut hashes = HashMap::new();
		for line in raw.lines() {
			let line = line.trim();
			if line.is_empty() {
				continue;
			}
			let (arch, hash) = line
				.split_once(char::is_whitespace)
				.ok_or_else(|| anyhow!("malformed hashes line: {line:?}"))?;
			hashes.insert(arch.to_owned(), hash.trim().to_owned());
		}
		ensure!(
			!hashes.is_empty(),
			"agent bundle {} has no hashes",
			dir.display()
		);
		Ok(Self { dir, hashes })
	}

	fn binary(&self, arch: &str) -> PathBuf {
		self.dir.join(format!("remowt-agent-{arch}"))
	}

	fn local_binary(&self) -> Result<PathBuf> {
		let arch = env::consts::ARCH;
		let path = self.binary(arch);
		ensure!(
			path.is_file(),
			"no local remowt-agent build for arch {arch} in bundle {}",
			self.dir.display()
		);
		Ok(path)
	}
}

async fn run(sess: &Handle<SshHandler>, cmd: &str) -> Result<(Option<u32>, Vec<u8>)> {
	let ch = sess.channel_open_session().await?;
	ch.exec(true, cmd).await?;

	let mut child = SshExecChild::from_exec(ch);
	drop(child.stdin);
	drain_to_tracing(child.stderr, cmd.to_owned(), true);

	let mut out = Vec::new();
	child.stdout.read_to_end(&mut out).await?;
	let code = child.exit.await.ok().flatten();
	Ok((code, out))
}

async fn run_string_ok(sess: &Handle<SshHandler>, cmd: &str) -> Result<String> {
	let (code, mut out) = run(sess, cmd).await?;
	ensure!(
		code == Some(0),
		"remote command failed (exit {code:?}): {cmd}"
	);
	if !out.is_empty() {
		ensure!(
			out.ends_with(b"\n"),
			"remote command was not newline-terminated: {cmd}: {out:?}"
		);
		out.pop();
	}
	String::from_utf8(out).context("expected utf8 output for command")
}

async fn deploy_agent(sess: &Handle<SshHandler>, bundle: &AgentBundle) -> Result<Utf8PathBuf> {
	debug!("uname -a");
	let arch = run_string_ok(sess, "uname -m").await?;
	let hash = bundle
		.hashes
		.get(&arch)
		.ok_or_else(|| anyhow!("no remowt-agent build for remote arch {arch:?}"))?;

	debug!("get dir");
	let cache = run_string_ok(sess, "echo \"$XDG_CACHE_HOME\"").await?;
	let dir = if cache.is_empty() {
		let home = run_string_ok(sess, "echo \"$HOME\"").await?;
		ensure!(
			!home.is_empty(),
			"remote $HOME and $XDG_CACHE_HOME both empty"
		);
		Utf8PathBuf::from(home).join(".cache/remowt")
	} else {
		Utf8PathBuf::from(cache).join("remowt")
	};
	let path = dir.join(hash);

	debug!("presence");
	let (present, _) = run(sess, &format!("test -x {}", sh_quote(&path))).await?;
	if present != Some(0) {
		let bin = bundle.binary(&arch);
		debug!("read");
		let bytes = fs::read(&bin)
			.await
			.with_context(|| format!("reading agent binary {}", bin.display()))?;
		debug!("upload");
		upload_agent(sess, &dir, &path, bytes).await?;
	}
	Ok(path)
}

async fn upload_agent(
	sess: &Handle<SshHandler>,
	dir: &Utf8Path,
	path: &Utf8Path,
	bytes: Vec<u8>,
) -> Result<()> {
	debug!("mkdirp");
	run_string_ok(sess, &format!("mkdir -p {}", sh_quote(dir))).await?;

	let tmp = dir.join(format!("tmp.{}", Uuid::new_v4()));
	let ch = sess.channel_open_session().await?;
	debug!("cat");
	ch.exec(true, format!("cat > {}", sh_quote(&tmp))).await?;

	let mut child = SshExecChild::from_exec(ch);
	child
		.stdin
		.write_all(&bytes)
		.await
		.context("sending agent binary")?;
	child
		.stdin
		.shutdown()
		.await
		.context("sending agent binary")?;
	let code = child.wait().await;
	ensure!(code == Some(0), "agent upload failed (exit {code:?})");

	debug!("chmod");
	run_string_ok(sess, &format!("chmod 0755 {}", sh_quote(&tmp))).await?;
	run_string_ok(
		sess,
		&format!("mv -f {} {}", sh_quote(&tmp), sh_quote(path)),
	)
	.await?;
	Ok(())
}

pub struct SshHandler {
	host: String,
	port: u16,
	subs: Subs,
	known_hosts: Option<PathBuf>,
	refused: Arc<Mutex<Option<(Trust, russh::keys::PublicKey)>>>,
}
impl Handler for SshHandler {
	type Error = russh::Error;
	async fn check_server_key(
		&mut self,
		server_public_key: &PublicKeyOrCertificate,
	) -> Result<bool, Self::Error> {
		let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key else {
			return Ok(false);
		};
		let trust = match &self.known_hosts {
			Some(path) => known_hosts::check_known_hosts_path(&self.host, self.port, key, path)?,
			None => known_hosts::check_known_hosts(&self.host, self.port, key)?,
		};
		if trust != Trust::Known {
			*self.refused.lock().expect("lock") = Some((trust, key.clone()));
		}
		Ok(trust == Trust::Known)
	}
	async fn server_channel_open_forwarded_streamlocal(
		&mut self,
		channel: Channel<Msg>,
		socket_path: &str,
		reply: ChannelOpenHandle,
		_session: &mut Session,
	) -> Result<(), Self::Error> {
		let Some(ch) = self
			.subs
			.lock()
			.expect("lock")
			.remove(&Utf8PathBuf::from(socket_path))
		else {
			return Err(russh::Error::WrongChannel);
		};
		reply.accept().await;
		let _ = ch.send(channel);
		Ok(())
	}
}

#[derive(Clone)]
struct SshSession(Arc<RwLock<Arc<Handle<SshHandler>>>>);

impl SshSession {
	fn new(handle: Arc<Handle<SshHandler>>) -> Self {
		Self(Arc::new(RwLock::new(handle)))
	}
	fn get(&self) -> Arc<Handle<SshHandler>> {
		self.0.read().expect("lock").clone()
	}
	fn set(&self, handle: Arc<Handle<SshHandler>>) {
		*self.0.write().expect("lock") = handle;
	}
}

#[derive(Debug, Clone, Default)]
pub struct SshOptions {
	pub identity: Option<PathBuf>,
	pub known_hosts: Option<PathBuf>,
	pub disable_iroh: bool,
}

struct SshTarget {
	hostname: String,
	port: u16,
	login: Login,
	options: SshOptions,
}

struct ReconnectCtx {
	target: SshTarget,
	sock: Utf8PathBuf,
	key: KeyPair,
	agent_key: Mutex<PublicKey>,
}

#[derive(Clone)]
struct PrivilegedLink {
	sock: Utf8PathBuf,
	key: KeyPair,
	agent_key: PublicKey,
}

struct ExitWatch {
	exited: watch::Receiver<bool>,
	task: JoinHandle<()>,
}

impl ExitWatch {
	fn new(exit: impl Future<Output = ()> + Send + 'static) -> Self {
		let (tx, exited) = watch::channel(false);
		let task = tokio::spawn(async move {
			exit.await;
			let _ = tx.send(true);
		});
		Self { exited, task }
	}

	fn of_process(child: RemowtDetached) -> Self {
		Self::new(async move {
			match child.wait().await {
				Ok(status) => debug!(?status, "privileged agent exited"),
				Err(e) => debug!("lost track of the privileged agent: {e:#}"),
			}
		})
	}

	fn of_unit(remowt: &Remowt, unit: String) -> Self {
		let client: elevation::Client<BifConfig> = remowt.endpoints();
		let remowt = Arc::downgrade(&remowt.0);
		Self::new(async move {
			loop {
				match client.wait(unit.clone()).await {
					Err(elevation::Error::Rpc(bifrostlink::RpcError::Disconnected)) => {
						if lost(&remowt).is_none() {
							return;
						}
					}
					Err(e) => return debug!("lost track of the privileged agent: {e}"),
					Ok(()) => return debug!("privileged agent exited"),
				}
			}
		})
	}

	fn gone(&self) -> bool {
		*self.exited.borrow()
	}
}

impl Drop for ExitWatch {
	fn drop(&mut self) {
		self.task.abort();
	}
}

struct StartedPrivileged {
	link: PrivilegedLink,
	closed: oneshot::Receiver<()>,
	exit: ExitWatch,
}

async fn dial_ssh(target: &SshTarget, subs: Subs) -> Result<Handle<SshHandler>> {
	let mut again = LOGIN_REDIALS;
	loop {
		let mut sess = meet_ssh(target, &subs).await?;
		let Err(e) = target.login.log_in(&mut sess).await else {
			return Ok(sess);
		};
		if again == 0 || !sess.is_closed() || !target.login.has_answers() {
			return Err(e);
		}
		debug!(
			"{} didn't wait for the login, connecting again",
			target.hostname
		);
		again -= 1;
	}
}

/// The user is asked between two connections, since a host doesn't wait for long during a handshake.
async fn meet_ssh(target: &SshTarget, subs: &Subs) -> Result<Handle<SshHandler>> {
	let refused = Arc::default();
	let e = match reach_ssh(target, subs.clone(), Arc::clone(&refused)).await {
		Ok(sess) => return Ok(sess),
		Err(e) => e,
	};
	let refused = refused.lock().expect("lock").take();
	let (host, port) = (&target.hostname, target.port);
	match refused {
		Some((Trust::Unknown, key)) => {
			target.login.accept_host(host, port, &key).await?;
			known_hosts::learn(host, port, &key, target.options.known_hosts.as_deref())
				.context("saving the host key")?;
		}
		Some((Trust::Revoked, _)) => bail!("the key of {host} is revoked in known_hosts"),
		_ => {
			if let Some(russh::Error::Keys(russh::keys::Error::KeyChanged { line })) =
				e.downcast_ref()
			{
				bail!("the key of {host} is not the one on line {line} of known_hosts");
			}
			return Err(e);
		}
	}
	reach_ssh(target, subs.clone(), Arc::default()).await
}

async fn reach_ssh(
	target: &SshTarget,
	subs: Subs,
	refused: Arc<Mutex<Option<(Trust, russh::keys::PublicKey)>>>,
) -> Result<Handle<SshHandler>> {
	let mut config = Config::default();
	config.nodelay = true;
	config.window_size = SSH_WINDOW;
	config.keepalive_interval = Some(KEEPALIVE);
	config.keepalive_max = MISSED_KEEPALIVES;
	let connecting = connect(
		Arc::new(config),
		(target.hostname.clone(), target.port),
		SshHandler {
			host: target.hostname.clone(),
			port: target.port,
			subs,
			known_hosts: target.options.known_hosts.clone(),
			refused,
		},
	);
	let sess = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
		.await
		.with_context(|| format!("{} doesn't answer", target.hostname))??;
	Ok(sess)
}

async fn spawn_listen_agent(
	sess: &Handle<SshHandler>,
	id: ConnId,
	agent_path: &Utf8Path,
	sock: &Utf8Path,
	key: &KeyPair,
) -> Result<PublicKey> {
	let ch = sess.channel_open_session().await?;
	ch.exec(
		true,
		format!(
			"setsid {} real-agent --login-session --id {id} --listen {} --client-key {}",
			sh_quote(agent_path),
			sh_quote(sock),
			key_to_hex(&key.public())
		),
	)
	.await?;
	let mut child = SshExecChild::from_exec(ch);
	drop(child.stdin);
	drain_to_tracing(child.stderr, "agent".to_owned(), true);
	let agent_key = tokio::time::timeout(AGENT_START_TIMEOUT, read_key(&mut child.stdout))
		.await
		.context("the agent did not start in time")??;
	drain_to_tracing(child.stdout, "agent".to_owned(), false);
	Ok(agent_key)
}

async fn link_by_key<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
	stream: S,
	key: &KeyPair,
	agent_key: PublicKey,
	agent: &Address,
) -> Result<(Link<Address>, oneshot::Receiver<()>)> {
	let (reader, writer) = tokio::io::split(stream);
	let (port, closed) = watched_port(reader, writer);
	let methods = Methods::new().method(Initiator::new(key.clone(), agent_key));
	let link = link::connect(port, &methods, &Address::User, agent)
		.await
		.context("linking to the agent")?;
	Ok((link, closed))
}

impl ReconnectCtx {
	async fn link(
		&self,
		sess: &Handle<SshHandler>,
		agent: &Address,
	) -> Result<(Link<Address>, oneshot::Receiver<()>)> {
		let ch = sess
			.channel_open_direct_streamlocal(self.sock.as_str())
			.await
			.context("connecting to agent socket")?;
		let agent_key = *self.agent_key.lock().expect("not poisoned");
		link_by_key(ch.into_stream(), &self.key, agent_key, agent).await
	}
}

enum Transport {
	Ssh {
		sess: SshSession,
		subs: Subs,
		runtime_dir: Utf8PathBuf,
		agent_path: Utf8PathBuf,
	},
	Local {
		agent_path: PathBuf,
		runtime_dir: Utf8PathBuf,
	},
}

impl Drop for RemowtInner {
	fn drop(&mut self) {
		self.net
			.0
			.peered
			.lock()
			.expect("lock")
			.retain(|(one, other), _| *one != self.id && *other != self.id);
		self.rpc.remove_direct(Address::Agent(self.id));
		self.rpc.remove_direct(Address::AgentPrivileged(self.id));
	}
}

struct RemowtInner {
	id: ConnId,
	net: Network,
	transport: Transport,
	rpc: Rpc<BifConfig>,
	elevated: tokio::sync::Mutex<Option<PrivilegedLink>>,
	epoch: watch::Sender<u64>,
	#[allow(dead_code)]
	children: Mutex<Vec<tokio::process::Child>>,
	_runtime_tmp: Option<TempDir>,
	user: String,
	host: String,
	iroh: IrohState,
	reconnect: Option<ReconnectCtx>,
}

type Peering = Arc<tokio::sync::Mutex<Option<Peered>>>;

struct Peered {
	epochs: (u64, u64),
	_allowed: Resource<()>,
	_dialed: Resource<()>,
}

struct NetworkInner {
	rpc: Rpc<BifConfig>,
	datagrams: Arc<DatagramHub>,
	carriers: Arc<pipe::IrohCarriers>,
	endpoints: Endpoints,
	peered: Mutex<HashMap<(ConnId, ConnId), Peering>>,
	asker: Option<Arc<dyn Asker>>,
	unlocked: Arc<Unlocked>,
}

/// The user side of one bifrostlink network. Connections opened in the same network share its
/// `Rpc`, so what the user serves is registered once and every agent has an address the others
/// could be told about.
#[derive(Clone)]
pub struct Network(Arc<NetworkInner>);

impl Network {
	pub fn new() -> Self {
		Self::build(None)
	}

	/// Like [`Network::new`], with `prompter` asked for the passphrases and passwords of ssh logins.
	pub fn with_prompter(prompter: impl Prompter + 'static) -> Self {
		Self::build(Some(Arc::new(prompter)))
	}

	fn build(asker: Option<Arc<dyn Asker>>) -> Self {
		let rpc = Rpc::<BifConfig>::new(Address::User);
		let datagrams = DatagramHub::new(&rpc);
		let carriers = Arc::new(pipe::IrohCarriers::default());
		rpc.add_pipe_carrier(pipe::IROH, pipe::IROH_RANK, carriers.clone());
		Self(Arc::new(NetworkInner {
			rpc,
			datagrams,
			carriers,
			endpoints: Endpoints::default(),
			peered: Mutex::new(HashMap::new()),
			asker,
			unlocked: Arc::default(),
		}))
	}

	pub fn rpc(&self) -> Rpc<BifConfig> {
		self.0.rpc.clone()
	}

	pub async fn close(&self) {
		self.0.endpoints.close().await;
	}
}

impl Default for Network {
	fn default() -> Self {
		Self::new()
	}
}

struct IrohState {
	endpoint: Mutex<Option<OwnedEndpoint>>,
	setup: Mutex<Option<Resource<IrohEndpointAddr>>>,
	dialer: Arc<TunnelDialer>,
}

impl IrohState {
	fn new(net: &Network, agent: Address) -> Self {
		let dialer = Arc::new(TunnelDialer::new(net.0.datagrams.router(agent.clone())));
		net.0.carriers.add(agent, &dialer);
		Self {
			endpoint: Mutex::new(None),
			setup: Mutex::new(None),
			dialer,
		}
	}

	fn reset(&self) {
		self.dialer.clear();
		self.setup.lock().expect("lock").take();
		self.endpoint.lock().expect("lock").take();
	}
}

pub(crate) struct RemoteDir {
	path: Utf8PathBuf,
	_dir: TempDirHandle,
}

impl std::ops::Deref for RemoteDir {
	type Target = Utf8Path;

	fn deref(&self) -> &Utf8Path {
		&self.path
	}
}

#[derive(Clone)]
pub struct Remowt(Arc<RemowtInner>);

pub type RemowtRemote = Remote<BifConfig>;

impl Remowt {
	/// Connect to the remote host over ssh, detect the architecture and deploy the required
	/// agent binary.
	pub async fn connect(host: &str, bundle: &AgentBundle, remowt_user: String) -> Result<Self> {
		Self::connect_with(host, bundle, remowt_user, SshOptions::default()).await
	}

	pub async fn connect_with(
		host: &str,
		bundle: &AgentBundle,
		remowt_user: String,
		options: SshOptions,
	) -> Result<Self> {
		Self::connect_in(&Network::new(), host, bundle, remowt_user, options).await
	}

	pub async fn connect_in(
		net: &Network,
		host: &str,
		bundle: &AgentBundle,
		remowt_user: String,
		options: SshOptions,
	) -> Result<Self> {
		let disable_iroh = options.disable_iroh;
		let named = host.to_owned();
		let (user_override, host) = match host.split_once('@') {
			Some((user, host)) => (Some(user.to_owned()), host),
			None => (None, host),
		};
		let conf = russh_config::parse_home(host)?;
		let port = conf.host_config.port.or(conf.port).unwrap_or(22);
		let hostname = conf
			.host_config
			.hostname
			.clone()
			.unwrap_or_else(|| conf.host_name.clone());
		let user = user_override
			.or_else(|| conf.host_config.user.clone())
			.or_else(|| conf.user.clone())
			.unwrap_or_else(|| env::var("USER").unwrap_or_else(|_| "root".to_owned()));
		let login = Login::new(
			user,
			named.clone(),
			options.identity.clone(),
			conf.host_config.identity_file.clone(),
			conf.host_config.strict_host_key_checking == Some(true),
			net.0.asker.clone(),
			net.0.unlocked.clone(),
		);
		let target = SshTarget {
			hostname,
			port,
			login,
			options,
		};

		let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
		let sess = Arc::new(dial_ssh(&target, subs.clone()).await?);

		debug!("deploying agent");
		let agent_path = deploy_agent(&sess, bundle).await?;

		debug!("runtime dir");
		let runtime_dir = remote_runtime_dir(&sess).await?;

		let id = ConnId::generate();
		let rpc = net.rpc();

		let mut agent_closed = None;
		let mut reconnect = None;
		if env::var_os("REMOWT_NO_RECONNECT").is_none() {
			let sock = runtime_dir.join(format!("remowt-agent-{}.sock", Uuid::new_v4()));
			let key = KeyPair::generate();
			debug!("starting listening agent");
			let agent_key = spawn_listen_agent(&sess, id, &agent_path, &sock, &key).await?;
			let ctx = ReconnectCtx {
				target,
				sock,
				key,
				agent_key: Mutex::new(agent_key),
			};
			let (link, closed) = ctx.link(&sess, &Address::Agent(id)).await?;
			rpc.add_link(link, Rtt(0))?;
			agent_closed = Some(closed);
			reconnect = Some(ctx);
		} else {
			let cmd_chan = sess.channel_open_session().await?;
			debug!("starting agent");
			cmd_chan
				.exec(
					true,
					format!(
						"{} real-agent --login-session --id {id}",
						sh_quote(&agent_path)
					),
				)
				.await?;

			let child = SshExecChild::from_exec(cmd_chan);
			drain_to_tracing(child.stderr, "agent".to_owned(), true);
			link::reach(
				&rpc,
				child_port(child.stdout, child.stdin),
				&Address::Agent(id),
			)
			.await?;
		}

		let iroh = IrohState::new(net, Address::Agent(id));
		let remowt = Self(Arc::new(RemowtInner {
			id,
			net: net.clone(),
			transport: Transport::Ssh {
				sess: SshSession::new(sess),
				subs,
				runtime_dir,
				agent_path,
			},
			rpc,
			elevated: tokio::sync::Mutex::new(None),
			epoch: watch::Sender::new(0),
			children: Mutex::new(Vec::new()),
			_runtime_tmp: None,
			user: remowt_user,
			host: named,
			iroh,
			reconnect,
		}));
		if !disable_iroh {
			remowt.setup_iroh().await;
		}
		if let Some(closed) = agent_closed {
			spawn_reconnect_supervisor(&remowt, closed);
		}
		Ok(remowt)
	}

	/// "Connect" to the local machine's agent, by starting the agent binary locally.
	pub async fn connect_local(bundle: &AgentBundle, user: String) -> Result<Self> {
		Self::connect_local_in(&Network::new(), bundle, user).await
	}

	pub async fn connect_local_in(
		net: &Network,
		bundle: &AgentBundle,
		user: String,
	) -> Result<Self> {
		let agent_path = bundle.local_binary()?;
		let id = ConnId::generate();
		let mut child = tokio::process::Command::new(&agent_path)
			.arg("real-agent")
			.arg("--id")
			.arg(id.to_string())
			.arg("--local")
			.stdin(std::process::Stdio::piped())
			.stdout(std::process::Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.with_context(|| format!("spawning agent binary {}", agent_path.display()))?;
		let stdin = child.stdin.take().expect("stdin piped");
		let stdout = child.stdout.take().expect("stdout piped");

		let rpc = net.rpc();
		link::reach(&rpc, child_port(stdout, stdin), &Address::Agent(id)).await?;

		let (runtime_dir, runtime_tmp) = local_runtime_dir()?;

		let iroh = IrohState::new(net, Address::Agent(id));
		let remowt = Self(Arc::new(RemowtInner {
			id,
			net: net.clone(),
			transport: Transport::Local {
				agent_path,
				runtime_dir,
			},
			rpc,
			elevated: tokio::sync::Mutex::new(None),
			epoch: watch::Sender::new(0),
			children: Mutex::new(vec![child]),
			_runtime_tmp: runtime_tmp,
			user,
			host: "this machine".to_owned(),
			iroh,
			reconnect: None,
		}));
		Ok(remowt)
	}

	/// Get the handle to the underlying russh session handle.
	pub fn ssh(&self) -> Option<Arc<Handle<SshHandler>>> {
		match &self.0.transport {
			Transport::Ssh { sess, .. } => Some(sess.get()),
			Transport::Local { .. } => None,
		}
	}

	pub fn rpc(&self) -> Rpc<BifConfig> {
		self.0.rpc.clone()
	}

	pub fn id(&self) -> ConnId {
		self.0.id
	}
	pub fn agent(&self) -> Address {
		Address::Agent(self.0.id)
	}
	pub fn privileged_agent(&self) -> Address {
		Address::AgentPrivileged(self.0.id)
	}
	pub fn plugin(&self, id: u16) -> Address {
		Address::Plugin(self.0.id, id)
	}

	pub async fn load_plugin(&self, id: u16, name: &str) -> Result<Resource<()>> {
		let client: PluginEndpointsClient<BifConfig> = self.endpoints();
		client
			.load_plugin(id, name.to_owned())
			.await
			.map_err(|e| anyhow!("agent failed to load plugin: {e}"))
	}
	pub async fn run0_load_plugin_path(&self, id: u16, path: &str) -> Result<Resource<()>> {
		self.ensure_escalated().await?;
		let client: PluginEndpointsClient<BifConfig> =
			PluginEndpointsClient::new(self.0.rpc.remote(self.privileged_agent()));
		client
			.load_plugin_path(id, path.to_owned())
			.await
			.map_err(|e| anyhow!("privileged agent failed to load plugin: {e}"))
	}
	pub fn plugin_endpoints<R: From<Remote<BifConfig>>>(&self, id: u16) -> R {
		R::from(self.0.rpc.remote(self.plugin(id)))
	}

	pub fn endpoints<R: From<Remote<BifConfig>>>(&self) -> R {
		R::from(self.0.rpc.remote(self.agent()))
	}
	pub async fn run0_endpoints<R: From<Remote<BifConfig>>>(&self) -> Result<R> {
		self.ensure_escalated().await?;
		Ok(R::from(self.0.rpc.remote(self.privileged_agent())))
	}

	fn ensure_escalated(&self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
		Box::pin(async move {
			let mut elevated = self.0.elevated.lock().await;
			if elevated.is_some() {
				return Ok(());
			}
			let started = self.start_privileged().await?;
			*elevated = Some(started.link.clone());
			spawn_privileged_supervisor(self, started);
			Ok(())
		})
	}

	async fn start_privileged(&self) -> Result<StartedPrivileged> {
		let sock = self
			.runtime_dir()
			.join(format!("remowt-agent-privileged-{}.sock", Uuid::new_v4()));
		let key = KeyPair::generate();
		let (agent_key, exit) = if self.is_root().await {
			self.spawn_privileged(&sock, &key, false).await?
		} else {
			match self.elevate(&sock, &key).await? {
				Some(started) => started,
				None => self.spawn_privileged(&sock, &key, true).await?,
			}
		};
		let link = PrivilegedLink {
			sock,
			key,
			agent_key,
		};
		let closed = self.link_privileged(&link).await?;
		Ok(StartedPrivileged { link, closed, exit })
	}

	async fn elevate(
		&self,
		sock: &Utf8Path,
		key: &KeyPair,
	) -> Result<Option<(PublicKey, ExitWatch)>> {
		let unit = format!("{}-{}.service", self.0.user, Uuid::new_v4().simple());
		let client: elevation::Client<BifConfig> = self.endpoints();
		let said = client
			.start(
				unit.clone(),
				sock.to_owned(),
				key_to_hex(&key.public()),
				Utf8PathBuf::from(format!("{sock}.log")),
			)
			.await;
		match said {
			Ok(said) => Ok(Some((key_from_hex(&said)?, ExitWatch::of_unit(self, unit)))),
			Err(elevation::Error::Unavailable(e)) => {
				debug!("{e}, trying {SUDO}");
				Ok(None)
			}
			Err(e) => Err(anyhow!("{e}")),
		}
	}

	async fn spawn_privileged(
		&self,
		sock: &Utf8Path,
		key: &KeyPair,
		sudo: bool,
	) -> Result<(PublicKey, ExitWatch)> {
		let local = matches!(self.0.transport, Transport::Local { .. });
		let mut args = vec!["-w".to_owned()];
		if sudo {
			self.ensure_sudo().await?;
			args.push(SUDO.to_owned());
		}
		args.push(self.agent_path()?);
		args.push("real-agent".to_owned());
		args.push("--id".to_owned());
		args.push(self.0.id.to_string());
		args.push("--privileged".to_owned());
		if local {
			args.push("--local".to_owned());
		}
		args.push("--listen".to_owned());
		args.push(sock.to_string());
		args.push("--client-key".to_owned());
		args.push(key_to_hex(&key.public()));

		let log = Utf8PathBuf::from(format!("{sock}.log"));
		let said = Utf8PathBuf::from(format!("{sock}.key"));
		let child = self
			.spawn_detached(DetachedOptions {
				program: "setsid".to_owned(),
				args,
				stdout: Some(said.clone()),
				stderr: Some(log.clone()),
				..Default::default()
			})
			.await
			.context("spawning privileged agent")?;
		let mut exit = ExitWatch::of_process(child);

		loop {
			if let Some(agent_key) = self.key_in(&said).await {
				return Ok((agent_key, exit));
			}
			tokio::select! {
				_ = tokio::time::sleep(PRIVILEGED_POLL) => {}
				_ = exit.exited.wait_for(|gone| *gone) => {
					bail!("privileged agent exited before accepting a connection; its stderr is in {log}");
				}
			}
		}
	}

	/// The key that the privileged agent said, once it did.
	async fn key_in(&self, said: &Utf8Path) -> Option<PublicKey> {
		let fs: FsClient<BifConfig> = self.endpoints();
		let said = fs.read_file_tiny(said.to_owned()).await.ok()?;
		let said = String::from_utf8(said.to_vec()).ok()?;
		said.split_inclusive('\n')
			.filter(|line| line.ends_with('\n'))
			.find_map(|line| key_from_hex(line).ok())
	}

	async fn link_privileged(&self, to: &PrivilegedLink) -> Result<oneshot::Receiver<()>> {
		let stream = self.open_socket(&to.sock).await?;
		let agent = self.privileged_agent();
		let (link, closed) = link_by_key(stream, &to.key, to.agent_key, &agent).await?;
		self.0.rpc.replace_link(link, Rtt(0))?;
		Ok(closed)
	}

	async fn open_socket(&self, sock: &Utf8Path) -> Result<RemowtStream> {
		Ok(match &self.0.transport {
			Transport::Ssh { sess, .. } => RemowtStream::Ssh(
				sess.get()
					.channel_open_direct_streamlocal(sock.as_str())
					.await?
					.into_stream(),
			),
			Transport::Local { .. } => RemowtStream::Local(UnixStream::connect(sock).await?),
		})
	}

	fn agent_path(&self) -> Result<String> {
		Ok(match &self.0.transport {
			Transport::Ssh { agent_path, .. } => agent_path.to_string(),
			Transport::Local { agent_path, .. } => agent_path
				.to_str()
				.ok_or_else(|| anyhow!("local agent path is not utf-8"))?
				.to_owned(),
		})
	}

	/// Waits until the agent knows of everything that was dropped, so that leaving right after
	/// doesn't look like a lost link, during which it keeps running for a while.
	pub async fn settle(&self) {
		let fs: FsClient<BifConfig> = self.endpoints();
		let answered = tokio::time::timeout(SETTLE_TIMEOUT, fs.file_exists("/".into())).await;
		if answered.is_err() {
			debug!("the agent did not answer before leaving");
		}
	}

	async fn is_root(&self) -> bool {
		let mut cmd = self.cmd("id");
		cmd.arg("-u");
		let uid = cmd.run_string().await;
		matches!(uid.as_deref().map(str::trim), Ok("0"))
	}

	async fn ensure_sudo(&self) -> Result<()> {
		let probe = self
			.spawn(SpawnOptions {
				program: SUDO.to_owned(),
				args: vec!["--version".to_owned()],
				stdout: StdioMode::Null,
				stderr: StderrMode::Null,
				..Default::default()
			})
			.await;
		let child = probe.context("neither systemd with polkit nor sudo can elevate")?;
		let _ = child.wait().await;
		Ok(())
	}

	/// A directory on the agent's machine that is removed when this is dropped, or some time after
	/// the link is lost for good.
	pub(crate) async fn temp_dir(&self) -> Result<RemoteDir> {
		let fs: FsClient<BifConfig> = self.endpoints();
		let failed = |e| anyhow!("agent failed to create a directory: {e}");
		let dir = fs.temp_dir().await.map_err(|e| failed(e.to_string()))?;
		let path = dir.path().await.map_err(|e| failed(e.to_string()))?;
		Ok(RemoteDir { path, _dir: dir })
	}

	/// XDG_RUNTIME_DIR on the remote machine.
	pub fn runtime_dir(&self) -> Utf8PathBuf {
		match &self.0.transport {
			Transport::Ssh { runtime_dir, .. } => runtime_dir.clone(),
			Transport::Local { runtime_dir, .. } => runtime_dir.clone(),
		}
	}

	/// Bind unix listener socket on the remote machine with auto-generated path, returning the path.
	pub async fn bind_runtime_unix(&self, hint: &str) -> Result<(RemowtListener, Utf8PathBuf)> {
		let sock = self
			.runtime_dir()
			.join(format!("remowt-{hint}-{}.sock", Uuid::new_v4()));
		let listener = self.bind_unix(&sock).await?;
		Ok((listener, sock))
	}

	/// Bind unix listener socket on the remote machine on the specified path.
	pub async fn bind_unix(&self, path: &Utf8Path) -> Result<RemowtListener> {
		match &self.0.transport {
			Transport::Ssh { sess, subs, .. } => {
				let (tx, rx) = oneshot::channel();
				subs.lock().expect("lock").insert(path.to_owned(), tx);
				sess.get().streamlocal_forward(path.to_owned()).await?;
				Ok(RemowtListener::Ssh(rx))
			}
			Transport::Local { .. } => {
				let _ = std::fs::remove_file(path);
				Ok(RemowtListener::Local(
					socket::bind(path.as_std_path())?,
					path.to_owned(),
				))
			}
		}
	}

	/// Bind a data tunnel, preferring the iroh fast path when it is up.
	pub async fn pipe(&self, escalated: bool, hint: &str) -> Result<(Pipe, PipeAccept)> {
		let to = if escalated {
			self.privileged_agent()
		} else {
			self.agent()
		};
		Ok(self.0.rpc.remote(to).pipe(hint).await?)
	}

	/// Offer a unidirectional pipe where the remote agent reads (`PipeReader`)
	/// and this side writes (`PipeWriteAccept` -> `PipeWriteStream`).
	pub async fn read_pipe(
		&self,
		escalated: bool,
		hint: &str,
	) -> Result<(PipeReader, PipeWriteAccept)> {
		let to = if escalated {
			self.privileged_agent()
		} else {
			self.agent()
		};
		Ok(self.0.rpc.remote(to).read_pipe(hint).await?)
	}

	/// Offer a unidirectional pipe where the remote agent writes (`PipeWriter`)
	/// and this side reads (`PipeReadAccept` -> `PipeReadStream`).
	pub async fn write_pipe(
		&self,
		escalated: bool,
		hint: &str,
	) -> Result<(PipeWriter, PipeReadAccept)> {
		let to = if escalated {
			self.privileged_agent()
		} else {
			self.agent()
		};
		Ok(self.0.rpc.remote(to).write_pipe(hint).await?)
	}

	async fn setup_iroh(&self) {
		if std::env::var_os("REMOWT_NO_IROH").is_some() {
			debug!("REMOWT_NO_IROH set, skipping iroh fast tunnel");
			return;
		}
		if !matches!(self.0.transport, Transport::Ssh { .. }) {
			return;
		}
		match tokio::time::timeout(IROH_SETUP_TIMEOUT, self.try_setup_iroh()).await {
			Ok(Ok(())) => {}
			Ok(Err(e)) => warn!("iroh fast tunnel unavailable, using ssh: {e}"),
			Err(_) => {
				warn!("iroh fast tunnel setup timed out after {IROH_SETUP_TIMEOUT:?}, using ssh")
			}
		}
	}

	async fn try_setup_iroh(&self) -> Result<()> {
		use remowt_endpoints::iroh_tunnel::IrohTunnelClient;
		use remowt_link_shared::iroh_tunnel::{REMOWT_ALPN, addr_from_wire};

		let secret = iroh::SecretKey::generate();
		let client_id = secret.public();
		let ep = self.0.net.0.endpoints.bind(secret, false).await?;
		let client: IrohTunnelClient<BifConfig> =
			IrohTunnelClient::new(self.0.rpc.remote(self.agent()));
		let agent = client
			.setup(client_id)
			.await
			.map_err(|e| anyhow!("agent iroh setup failed: {e}"))?;
		let agent_id = agent.id;
		debug!(id = %ep.id(), %agent_id, "iroh endpoint bound, connecting to agent");
		let conn = ep.connect(addr_from_wire(&agent)?, REMOWT_ALPN).await?;
		ensure!(conn.remote_id() == agent_id, "iroh peer identity mismatch");
		debug!("iroh fast tunnel established");
		remowt_link_shared::iroh_tunnel::spawn_path_logger(conn.clone(), "client");
		pipe::serve_iroh(&self.0.rpc, &self.0.iroh.dialer, conn, self.agent());

		self.0.iroh.setup.lock().expect("lock").replace(agent);
		self.0.iroh.endpoint.lock().expect("lock").replace(ep);
		Ok(())
	}

	/// Has the two agents open an iroh link to each other, so that a pipe brokered between them
	/// can leave this machine's links. Does nothing when the link for the current connections is
	/// already set up; the agents fall back to relaying through here when they cannot reach each
	/// other directly.
	pub async fn peer(&self, other: &Remowt) -> Result<()> {
		use remowt_endpoints::iroh_tunnel::IrohTunnelClient;

		ensure!(
			Arc::ptr_eq(&self.0.net.0, &other.0.net.0),
			"agents of different networks cannot be peered"
		);
		ensure!(
			self.0.id != other.0.id,
			"an agent cannot be peered with itself"
		);
		if std::env::var_os("REMOWT_NO_IROH").is_some() {
			return Ok(());
		}
		let (accepting, dialing) = if self.0.id.0 < other.0.id.0 {
			(self, other)
		} else {
			(other, self)
		};
		let peering = self
			.0
			.net
			.0
			.peered
			.lock()
			.expect("lock")
			.entry((accepting.0.id, dialing.0.id))
			.or_default()
			.clone();
		let mut peering = peering.lock().await;
		let epochs = (*accepting.0.epoch.borrow(), *dialing.0.epoch.borrow());
		if peering.as_ref().is_some_and(|p| p.epochs == epochs) {
			return Ok(());
		}
		let acceptor: IrohTunnelClient<BifConfig> = accepting.endpoints();
		let dialer: IrohTunnelClient<BifConfig> = dialing.endpoints();
		let failed = |e| anyhow!("agent iroh peering failed: {e}");
		let accept_addr = acceptor.peer_addr().await.map_err(failed)?;
		let dial_addr = dialer.peer_addr().await.map_err(failed)?;
		let allowed = acceptor
			.peer_allow(dialing.agent(), dial_addr.id)
			.await
			.map_err(failed)?;
		let dialed = dialer
			.peer_dial(accepting.agent(), accept_addr)
			.await
			.map_err(failed)?;
		*peering = Some(Peered {
			epochs,
			_allowed: allowed,
			_dialed: dialed,
		});
		Ok(())
	}

	/// What this agent's iroh link to the other one has carried.
	pub async fn peer_report(&self, other: &Remowt) -> Result<String> {
		use remowt_endpoints::iroh_tunnel::IrohTunnelClient;

		let client: IrohTunnelClient<BifConfig> = self.endpoints();
		client
			.peer_report(other.agent())
			.await
			.map_err(|e| anyhow!("{e}"))
	}

	pub fn tunnel_report(&self) -> Option<String> {
		self.0.iroh.dialer.live_conn()?;
		Some(self.0.iroh.dialer.report())
	}

	pub fn datagram_router(&self) -> Arc<DatagramRouter> {
		self.0.iroh.dialer.router()
	}

	async fn reconnect_once(&self) -> Result<oneshot::Receiver<()>> {
		let Transport::Ssh {
			sess,
			subs,
			agent_path,
			..
		} = &self.0.transport
		else {
			bail!("reconnect requires the ssh transport");
		};
		let ctx = self
			.0
			.reconnect
			.as_ref()
			.ok_or_else(|| anyhow!("reconnect is not enabled"))?;

		debug!("redialing ssh");
		let new_sess = Arc::new(dial_ssh(&ctx.target, subs.clone()).await?);
		let agent = self.agent();
		let (link, closed, respawned) = match ctx.link(&new_sess, &agent).await {
			Ok((link, closed)) => (link, closed, false),
			Err(e) => {
				debug!("agent socket unavailable ({e:#}), respawning agent");
				let agent_key =
					spawn_listen_agent(&new_sess, self.0.id, agent_path, &ctx.sock, &ctx.key)
						.await?;
				*ctx.agent_key.lock().expect("not poisoned") = agent_key;
				let (link, closed) = ctx.link(&new_sess, &agent).await?;
				(link, closed, true)
			}
		};
		if respawned {
			self.0.iroh.reset();
		}
		sess.set(new_sess);
		self.0.rpc.replace_link(link, Rtt(0))?;
		info!(respawned, "linked to {} again", self.0.host);
		self.0.epoch.send_modify(|epoch| *epoch += 1);

		if !ctx.target.options.disable_iroh {
			self.restore_iroh(respawned).await;
		}
		Ok(closed)
	}

	async fn restore_iroh(&self, respawned: bool) {
		if !respawned && self.0.iroh.dialer.has_live_conn() {
			return;
		}
		self.0.iroh.reset();
		self.setup_iroh().await;
	}
}

/// The host of a link that ended although it is still in use, and nothing once the caller let go of
/// it.
fn lost(remowt: &Weak<RemowtInner>) -> Option<String> {
	let host = remowt.upgrade().map(|remowt| remowt.host.clone());
	if host.is_none() {
		debug!("the link was closed");
	}
	host
}

fn spawn_reconnect_supervisor(remowt: &Remowt, closed: oneshot::Receiver<()>) {
	let weak = Arc::downgrade(&remowt.0);
	tokio::spawn(async move {
		let mut closed = closed;
		loop {
			let _ = closed.await;
			let Some(host) = lost(&weak) else {
				return;
			};
			warn!("lost the link to {host}, reconnecting");
			let mut delay = Duration::from_secs(1);
			closed = loop {
				let Some(inner) = weak.upgrade() else {
					return;
				};
				let remowt = Remowt(inner);
				match remowt.reconnect_once().await {
					Ok(closed) => break closed,
					Err(e) => {
						drop(remowt);
						if lost(&weak).is_none() {
							return;
						}
						warn!("reconnecting to {host} failed: {e:#}, retrying in {delay:?}");
					}
				}
				tokio::time::sleep(delay).await;
				delay = (delay * 2).min(RECONNECT_MAX_BACKOFF);
			};
		}
	});
}

fn spawn_privileged_supervisor(remowt: &Remowt, started: StartedPrivileged) {
	let weak = Arc::downgrade(&remowt.0);
	let mut epoch = remowt.0.epoch.subscribe();
	tokio::spawn(async move {
		let mut started = started;
		loop {
			let _ = (&mut started.closed).await;
			let Some(host) = lost(&weak) else {
				return;
			};
			warn!("lost the link to the privileged agent on {host}, reconnecting");
			let mut delay = Duration::from_secs(1);
			loop {
				let Some(inner) = weak.upgrade() else {
					return;
				};
				let remowt = Remowt(inner);
				let gone = started.exit.gone();
				if gone {
					warn!("the privileged agent on {host} is gone, starting a new one");
					match remowt.start_privileged().await {
						Ok(fresh) => {
							*remowt.0.elevated.lock().await = Some(fresh.link.clone());
							started = fresh;
							info!("restarted the privileged agent on {host}");
							break;
						}
						Err(e) => warn!("restarting the privileged agent on {host} failed: {e:#}"),
					}
				} else {
					match remowt.link_privileged(&started.link).await {
						Ok(closed) => {
							started.closed = closed;
							info!("linked to the privileged agent on {host} again");
							break;
						}
						Err(e) => {
							debug!("reconnecting to the privileged agent on {host} failed: {e:#}")
						}
					}
				}
				drop(remowt);
				tokio::select! {
					_ = tokio::time::sleep(delay) => {}
					_ = epoch.changed() => {}
					_ = started.exit.exited.wait_for(|gone| *gone), if !gone => {}
				}
				delay = (delay * 2).min(RECONNECT_MAX_BACKOFF);
			}
		}
	});
}

pub(crate) fn drain_to_tracing(
	stream: impl AsyncRead + Unpin + 'static + Send,
	context: String,
	stderr: bool,
) -> JoinHandle<()> {
	tokio::spawn(
		async move {
			let mut reader = BufReader::new(stream);
			let mut buf = Vec::with_capacity(4096);
			loop {
				buf.clear();
				match reader.read_until(b'\n', &mut buf).await {
					Ok(0) => break,
					Ok(_) => {
						let line = String::from_utf8_lossy(buf.strip_suffix(b"\n").unwrap_or(&buf));
						if stderr {
							forward_log(&context, &line);
						} else {
							info!(context = %context, "{line}");
						}
					}
					Err(e) => {
						warn!(context = %context, "child stdio read failed: {e}");
						break;
					}
				}
			}
		}
		.in_current_span(),
	)
}

fn forward_log(context: &str, line: &str) {
	let (level, text) = line.trim_start().split_once(' ').unwrap_or_default();
	match level {
		"ERROR" => error!(context = %context, "{text}"),
		"WARN" => warn!(context = %context, "{text}"),
		"INFO" => info!(context = %context, "{text}"),
		"DEBUG" => debug!(context = %context, "{text}"),
		"TRACE" => trace!(context = %context, "{text}"),
		_ => warn!(context = %context, "{line}"),
	}
}

fn local_runtime_dir() -> Result<(Utf8PathBuf, Option<TempDir>)> {
	if let Ok(dir) = env::var("XDG_RUNTIME_DIR")
		&& !dir.is_empty()
	{
		return Ok((Utf8PathBuf::from(dir), None));
	}
	let tmp = socket::private_dir("remowt.")?;
	let dir = Utf8PathBuf::from_path_buf(tmp.path().to_owned())
		.map_err(|p| anyhow!("temp dir {} is not utf-8", p.display()))?;
	Ok((dir, Some(tmp)))
}

async fn remote_runtime_dir(sess: &Handle<SshHandler>) -> Result<Utf8PathBuf> {
	let dir = run_string_ok(sess, "echo \"$XDG_RUNTIME_DIR\"").await?;
	let dir = dir.trim();
	if dir.is_empty() {
		let tmp = run_string_ok(sess, "mktemp -d /tmp/remowt.XXXXXXXXXXXX").await?;
		Ok(Utf8PathBuf::from(tmp))
	} else {
		Ok(Utf8PathBuf::from(dir))
	}
}
