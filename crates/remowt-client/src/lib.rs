use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use bifrostlink::declarative::RemoteEndpoints;
use bifrostlink::{Remote, Rpc, Rtt};
use bifrostlink_ports::unix_socket::from_socket;
use camino::{Utf8Path, Utf8PathBuf};
use remowt_link_shared::plugin::PluginEndpointsClient;
use remowt_link_shared::port::child_port;
use remowt_link_shared::{Address, BifConfig};
use russh::client::{connect, Config, Handle, Handler, Msg, Session};
use russh::keys::agent::client::AgentClient;
use russh::keys::agent::AgentIdentity;
use russh::keys::check_known_hosts;
use russh::keys::ssh_key::PublicKey;
use russh::Channel;
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::oneshot::{self, channel};
use tokio::{
	fs,
	io::{AsyncReadExt as _, AsyncWriteExt as _},
};
use tracing::{debug, error};
use uuid::Uuid;

use self::port::channel_port;
use self::subprocess::RemowtChild;

pub mod editor;
mod forwarded;
mod port;
#[cfg(feature = "shell")]
mod shell;
mod subprocess;

pub use forwarded::{RemowtListener, RemowtStream};
#[cfg(feature = "shell")]
pub use shell::{RemowtShell, RemowtShellResizer};

type Subs = Arc<Mutex<HashMap<Utf8PathBuf, oneshot::Sender<Channel<Msg>>>>>;

fn sh_quote(s: impl AsRef<str>) -> String {
	format!("'{}'", s.as_ref().replace('\'', "'\\''"))
}

const ESCALATORS: [(&str, &[&str]); 2] = [("run0", &["--background=", "--pipe"]), ("sudo", &[])];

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

	let mut child = RemowtChild::from_exec(ch);
	drop(child.stdin);

	let mut out = Vec::new();
	let mut err = Vec::new();
	tokio::try_join!(
		child.stdout.read_to_end(&mut out),
		child.stderr.read_to_end(&mut err),
	)?;
	if !err.is_empty() {
		error!("remote stderr: {}", String::from_utf8_lossy(&err).trim());
	}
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
	let cache = run_string_ok(sess, "echo \"$XDG_CACHE_HOME\"")
		.await?
		.to_owned();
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

	let mut child = RemowtChild::from_exec(ch);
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

async fn detect_escalation(
	sess: &Handle<SshHandler>,
) -> Result<(&'static str, &'static [&'static str])> {
	for (tool, flags) in ESCALATORS {
		// `tool` is a fixed identifier (no metacharacters), safe to interpolate.
		let (code, _) = run(sess, &format!("command -v {tool}")).await?;
		if code == Some(0) {
			return Ok((tool, flags));
		}
	}
	bail!("no escalation tool found on remote")
}

fn privileged_cmd(tool: &str, flags: &[&str], agent_path: &Utf8Path, path: Option<&str>) -> String {
	let mut parts = vec![tool.to_owned()];
	parts.extend(flags.iter().map(|f| f.to_string()));
	parts.push(sh_quote(agent_path));
	parts.push("real-agent".to_owned());
	parts.push("--privileged".to_owned());
	if let Some(p) = path {
		parts.push("--path".to_owned());
		parts.push(sh_quote(p));
	}
	parts.join(" ")
}

fn find_in_path(name: &str) -> Option<std::path::PathBuf> {
	let path = env::var_os("PATH")?;
	env::split_paths(&path)
		.map(|dir| dir.join(name))
		.find(|p| p.is_file())
}

pub struct SshHandler {
	host: String,
	port: u16,
	subs: Subs,
}
impl Handler for SshHandler {
	type Error = russh::Error;
	async fn check_server_key(
		&mut self,
		server_public_key: &PublicKey,
	) -> Result<bool, Self::Error> {
		Ok(check_known_hosts(&self.host, self.port, server_public_key)?)
	}
	async fn server_channel_open_forwarded_streamlocal(
		&mut self,
		channel: Channel<Msg>,
		socket_path: &str,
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
		let _ = ch.send(channel);
		Ok(())
	}
}

enum Transport {
	Ssh {
		sess: Arc<Handle<SshHandler>>,
		subs: Subs,
		runtime_dir: Utf8PathBuf,
		agent_path: Utf8PathBuf,
	},
	Local {
		agent_path: PathBuf,
		runtime_dir: Utf8PathBuf,
	},
}

pub struct Remowt {
	transport: Transport,
	rpc: Rpc<BifConfig>,
	elevated: tokio::sync::OnceCell<()>,
	children: Mutex<Vec<tokio::process::Child>>,
	_runtime_tmp: Option<TempDir>,
}

pub type RemowtRemote = Remote<BifConfig>;

impl Remowt {
	pub async fn connect(host: &str, bundle: &AgentBundle) -> Result<Self> {
		let conf = russh_config::parse_home(host)?;
		let port = conf.host_config.port.or(conf.port).unwrap_or(22);
		let hostname = conf
			.host_config
			.hostname
			.clone()
			.unwrap_or_else(|| conf.host_name.clone());
		let user = conf
			.user
			.clone()
			.unwrap_or_else(|| env::var("USER").unwrap_or_else(|_| "root".to_owned()));

		let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
		let mut sess = connect(
			Arc::new(Config::default()),
			(hostname.clone(), port),
			SshHandler {
				host: hostname,
				port,
				subs: subs.clone(),
			},
		)
		.await?;

		let mut agent = AgentClient::connect_env().await?;
		let rsa_hash = sess.best_supported_rsa_hash().await?.flatten();
		let mut authenticated = false;
		for ident in agent.request_identities().await? {
			let AgentIdentity::PublicKey { key, .. } = ident else {
				continue;
			};
			if sess
				.authenticate_publickey_with(user.clone(), key, rsa_hash, &mut agent)
				.await?
				.success()
			{
				authenticated = true;
				break;
			}
		}
		ensure!(authenticated, "ssh authentication failed");

		let sess = Arc::new(sess);

		debug!("deploying agent");
		let agent_path = deploy_agent(&sess, bundle).await?;

		debug!("runtime dir");
		let runtime_dir = remote_runtime_dir(&sess).await?;
		let primary = runtime_dir.join(format!("remowt-{}.sock", Uuid::new_v4()));

		let (onetx, onerx) = channel();
		subs.lock().expect("lock").insert(primary.clone(), onetx);
		sess.streamlocal_forward(primary.clone()).await?;

		let rpc = Rpc::<BifConfig>::new(Address::User);

		// TODO: ensure no injection is possible in the socket path.
		let cmd_chan = sess.channel_open_session().await?;
		debug!("starting agent");
		cmd_chan
			.exec(
				true,
				format!(
					"{} real-agent --path={}",
					sh_quote(&agent_path),
					sh_quote(&primary)
				),
			)
			.await?;

		let port = channel_port(
			onerx
				.await
				.map_err(|_| anyhow!("agent never opened its channel"))?,
		);
		rpc.add_direct(Address::Agent, port, Rtt(0));

		Ok(Self {
			transport: Transport::Ssh {
				sess,
				subs,
				runtime_dir,
				agent_path,
			},
			rpc,
			elevated: tokio::sync::OnceCell::new(),
			children: Mutex::new(Vec::new()),
			_runtime_tmp: None,
		})
	}

	pub async fn connect_local(bundle: &AgentBundle) -> Result<Self> {
		let agent_path = bundle.local_binary()?;
		let mut child = tokio::process::Command::new(&agent_path)
			.arg("real-agent")
			.stdin(std::process::Stdio::piped())
			.stdout(std::process::Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.with_context(|| format!("spawning agent binary {}", agent_path.display()))?;
		let stdin = child.stdin.take().expect("stdin piped");
		let stdout = child.stdout.take().expect("stdout piped");

		let rpc = Rpc::<BifConfig>::new(Address::User);
		rpc.add_direct(Address::Agent, child_port(stdout, stdin), Rtt(0));

		let (runtime_dir, runtime_tmp) = local_runtime_dir()?;

		Ok(Self {
			transport: Transport::Local {
				agent_path,
				runtime_dir,
			},
			rpc,
			elevated: tokio::sync::OnceCell::new(),
			children: Mutex::new(vec![child]),
			_runtime_tmp: runtime_tmp,
		})
	}

	pub fn ssh(&self) -> Option<Arc<Handle<SshHandler>>> {
		match &self.transport {
			Transport::Ssh { sess, .. } => Some(sess.clone()),
			Transport::Local { .. } => None,
		}
	}

	pub fn rpc(&self) -> Rpc<BifConfig> {
		self.rpc.clone()
	}

	pub fn endpoints<R: RemoteEndpoints<BifConfig>>(&self) -> R {
		R::wrap(self.rpc.remote(Address::Agent))
	}

	pub async fn load_plugin(&self, id: u16, name: &str) -> Result<()> {
		let client: PluginEndpointsClient<BifConfig> = self.endpoints();
		client
			.load_plugin(id, name.to_owned())
			.await?
			.map_err(|e| anyhow!("agent failed to load plugin: {e}"))
	}
	pub async fn run0_load_plugin_path(&self, id: u16, path: &str) -> Result<()> {
		self.ensure_elevated().await?;
		let client: PluginEndpointsClient<BifConfig> =
			PluginEndpointsClient::wrap(self.rpc.remote(Address::AgentPrivileged));
		client
			.load_plugin_path(id, path.to_owned())
			.await?
			.map_err(|e| anyhow!("privileged agent failed to load plugin: {e}"))
	}
	pub fn plugin_endpoints<R: RemoteEndpoints<BifConfig>>(&self, id: u16) -> R {
		R::wrap(self.rpc.remote(Address::Plugin(id)))
	}
	pub async fn run0_endpoints<R: RemoteEndpoints<BifConfig>>(&self) -> Result<R> {
		self.ensure_elevated().await?;
		Ok(R::wrap(self.rpc.remote(Address::AgentPrivileged)))
	}

	async fn ensure_elevated(&self) -> Result<()> {
		self.elevated
			.get_or_try_init(|| async {
				let port = match &self.transport {
					Transport::Ssh {
						sess, agent_path, ..
					} => {
						let (tool, flags) = detect_escalation(sess).await?;
						let ch = sess.channel_open_session().await?;
						ch.exec(true, privileged_cmd(tool, flags, agent_path, None))
							.await?;
						channel_port(ch)
					}
					Transport::Local { agent_path, .. } => {
						let sock = self
							.runtime_dir()
							.join(format!("remowt-priv-{}.sock", Uuid::new_v4()));
						let _ = std::fs::remove_file(&sock);
						let listener = UnixListener::bind(&sock)?;
						let (tool, flags) = ESCALATORS
							.iter()
							.find(|(t, _)| find_in_path(t).is_some())
							.ok_or_else(|| anyhow!("no escalation tool found"))?;
						let child = tokio::process::Command::new(tool)
							.args(*flags)
							.arg(agent_path)
							.arg("real-agent")
							.arg("--privileged")
							.arg("--path")
							.arg(sock.as_str())
							.kill_on_drop(true)
							.spawn()?;
						self.children.lock().expect("lock").push(child);
						let (stream, _) = listener.accept().await?;
						let _ = std::fs::remove_file(&sock);
						from_socket(stream)
					}
				};
				self.rpc.add_direct(Address::AgentPrivileged, port, Rtt(0));
				anyhow::Ok(())
			})
			.await?;
		Ok(())
	}

	pub async fn exec(&self, command: String) -> Result<RemowtChild> {
		let Some(sess) = self.ssh() else {
			bail!("exec should not be called on local")
		};
		let ch = sess.channel_open_session().await?;
		ch.exec(true, command).await?;
		Ok(RemowtChild::from_exec(ch))
	}

	fn runtime_dir(&self) -> Utf8PathBuf {
		match &self.transport {
			Transport::Ssh { runtime_dir, .. } => runtime_dir.clone(),
			Transport::Local { runtime_dir, .. } => runtime_dir.clone(),
		}
	}

	pub async fn forward_socket(&self, path: &Utf8Path) -> Result<RemowtListener> {
		match &self.transport {
			Transport::Ssh { sess, subs, .. } => {
				let (tx, rx) = oneshot::channel();
				subs.lock().expect("lock").insert(path.to_owned(), tx);
				sess.streamlocal_forward(path.to_owned()).await?;
				Ok(RemowtListener::Ssh(rx))
			}
			Transport::Local { .. } => {
				let _ = std::fs::remove_file(path);
				Ok(RemowtListener::Local(
					UnixListener::bind(path)?,
					path.to_owned(),
				))
			}
		}
	}
}

fn local_runtime_dir() -> Result<(Utf8PathBuf, Option<TempDir>)> {
	if let Ok(dir) = env::var("XDG_RUNTIME_DIR") {
		if !dir.is_empty() {
			return Ok((Utf8PathBuf::from(dir), None));
		}
	}
	let tmp = tempfile::Builder::new()
		.prefix("remowt.")
		.rand_bytes(12)
		.tempdir()?;
	let dir = Utf8PathBuf::from_path_buf(tmp.path().to_owned())
		.map_err(|p| anyhow!("temp dir {} is not utf-8", p.display()))?;
	Ok((dir, Some(tmp)))
}

async fn remote_runtime_dir(sess: &Handle<SshHandler>) -> Result<Utf8PathBuf> {
	let dir = run_string_ok(sess, "echo \"$XDG_RUNTIME_DIR\"").await?;
	let dir = dir.trim();
	if dir.is_empty() {
		remote_mktemp(sess).await
	} else {
		Ok(Utf8PathBuf::from(dir))
	}
}

async fn remote_mktemp(sess: &Handle<SshHandler>) -> Result<Utf8PathBuf> {
	let mut cmd_chan = sess.channel_open_session().await?;
	cmd_chan
		.exec(true, "mktemp -d remowt.XXXXXXXXXXXX --tmpdir")
		.await?;
	let mut stdout = vec![];
	loop {
		let Some(msg) = cmd_chan.wait().await else {
			bail!("unexpected channel end");
		};
		match msg {
			russh::ChannelMsg::Data { data } => stdout.extend(data.as_ref()),
			russh::ChannelMsg::ExitStatus { exit_status } => {
				if exit_status != 0 {
					bail!("mktemp failed");
				}
				break;
			}
			_ => {}
		}
	}
	ensure!(stdout.ends_with(b"\n"));
	stdout.pop();
	Ok(Utf8PathBuf::from(String::from_utf8(stdout)?))
}
