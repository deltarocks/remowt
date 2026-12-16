use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs::Permissions;
use std::future::pending;
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context as _;
use bifrostlink::Rpc;
use remowt_link_shared::port::watched_port;
use remowt_link_shared::session_cookie::{self, CookieHash};
use remowt_link_shared::{Address, BifConfig, gateway};
use remowt_polkit_shared::{Identity, PidDisplay, emphasize};
use remowt_ui_prompt::bifrost::{PromptEndpointsClient, serve_prompts};
use remowt_ui_prompt::rofi::RofiPrompter;
use remowt_ui_prompt::{PrependSourcePrompter, Prompter, Source};
use tempfile::TempDir;
use tokio::fs;
use tokio::net::UnixListener;
use tokio::task::AbortHandle;
use tracing::{debug, trace, warn};
use zbus::fdo;
use zbus::zvariant::{OwnedValue, Str};
use zbus::{Connection, interface};
use zbus_polkit::policykit1::Subject;

use crate::LinkEnded;
use crate::helper::{Helper, SocketHelper, SuidHelper};

struct CancelTaskOnDrop {
	tasks: Arc<Mutex<HashMap<String, AbortHandle>>>,
	handle: String,
}
impl Drop for CancelTaskOnDrop {
	fn drop(&mut self) {
		debug!("cancel on drop");
		if let Some(task) = self
			.tasks
			.lock()
			.expect("not poisoned")
			.remove(&self.handle)
		{
			task.abort();
		}
	}
}

struct Agent<H, P> {
	tasks: Arc<Mutex<HashMap<String, AbortHandle>>>,
	helper: H,
	prompter: P,
}
impl<H, P> Agent<H, P> {
	fn new(helper: H, prompter: P) -> Self {
		Agent {
			tasks: Arc::new(Mutex::new(HashMap::new())),
			helper,
			prompter,
		}
	}
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl<H, P> Agent<H, P>
where
	H: Helper + Clone + Send + Sync + 'static,
	P: Prompter + Clone + Send + Sync + 'static,
{
	/// BeginAuthentication method
	#[allow(clippy::too_many_arguments)]
	async fn begin_authentication(
		&self,
		action_id: String,
		message: String,
		_icon_name: String,
		mut details: BTreeMap<String, String>,
		cookie: String,
		identities: Vec<Identity>,
	) -> zbus::fdo::Result<()> {
		use std::fmt::Write;
		debug!("begin auth");
		let _cancel_guard = Arc::new(OnceLock::new());
		let task = {
			let helper = self.helper.clone();
			let prompter = self.prompter.clone();
			let cookie = cookie.clone();
			let _cancel_guard = _cancel_guard.clone();
			tokio::task::spawn(async move {
				let _cancel_guard = _cancel_guard.clone();
				trace!("conversation task");
				let mut description = format!("{message}\n\n<b>Action id:</b> {action_id}",);
				if let Some(subject) = details.remove("polkit.caller-pid") {
					let _ = write!(description, "\n<b>Caller:</b> ");
					if let Ok(pid) = subject.parse::<u32>() {
						let _ = write!(description, "{}", PidDisplay(pid));
					} else {
						let _ = write!(description, "{}", emphasize("invalid pid"));
					}
				}
				if let Some(subject) = details.remove("polkit.subject-pid") {
					let _ = write!(description, "\n<b>Subject:</b> ");
					if let Ok(pid) = subject.parse::<u32>() {
						let _ = write!(description, "{}", PidDisplay(pid));
					} else {
						let _ = write!(description, "{}", emphasize("invalid pid"));
					}
				}
				let mut prompter = PrependSourcePrompter {
					source: vec![Source(Cow::Borrowed("polkit agent"))],
					description: description.clone(),
					prompter,
				};

				let identity_displays: Vec<String> =
					identities.iter().map(|v| v.to_string()).collect();
				let identity_displays: Vec<&str> =
					identity_displays.iter().map(|v| v.as_str()).collect();
				debug!("choose identity");
				let choosen_identity = match identity_displays.len() {
					0 => {
						return Err(fdo::Error::AuthFailed(
							"no identity to authenticate as".to_owned(),
						));
					}
					1 => 0,
					_ => prompter
						.prompt_enum(
							"Identity",
							"Select identity to use for polkit authorization",
							&identity_displays,
							&[],
						)
						.await
						.map_err(prompt_err)?,
				};
				debug!("identity chosen");

				let _ = write!(
					description,
					"\n<b>Identity:</b> {}",
					identities[choosen_identity as usize]
				);
				prompter.description = description;

				prompter.source.push(Source(Cow::Borrowed("polkit daemon")));

				helper
					.help_me(
						&cookie,
						prompter,
						identities[choosen_identity as usize].clone(),
					)
					.await
					.map_err(|e| fdo::Error::Failed(e.to_string()))?;
				// let connection = Connection::system().await?;
				// let helper = PolkitHelperProxy::new(&connection).await?;

				Ok(())
			})
		};
		self.tasks
			.lock()
			.unwrap()
			.insert(cookie.clone(), task.abort_handle());
		debug!("abort handle stored");
		let _ = _cancel_guard.set(CancelTaskOnDrop {
			tasks: self.tasks.clone(),
			handle: cookie.clone(),
		});

		let _ = task.await;

		Ok(())
	}

	/// CancelAuthentication method
	async fn cancel_authentication(&self, cookie: &str) -> zbus::fdo::Result<()> {
		debug!("auth cancelled");
		if let Some(abort) = self.tasks.lock().unwrap().remove(cookie) {
			debug!("abort handle found");
			abort.abort();
		}
		// debug!("Authentication cancled ! {cookie}");
		Ok(())
	}
}

fn prompt_err(value: remowt_ui_prompt::Error) -> fdo::Error {
	use remowt_ui_prompt::Error;
	match value {
		Error::Cancelled(_) => fdo::Error::NoReply("input was cancelled".to_owned()),
		Error::Rpc(e) => fdo::Error::NoReply(format!("remote error occured: {e}")),
		Error::InputFailed(e) => fdo::Error::Failed(e.message),
	}
}

const OBJ_PATH: &str = "/org/freedesktop/PolicyKit1/AuthenticationAgent";

pub(crate) fn raise_nofile_limit() {
	use nix::sys::resource::{Resource, getrlimit, setrlimit};
	match getrlimit(Resource::RLIMIT_NOFILE) {
		Ok((soft, hard)) if soft < hard => {
			if let Err(e) = setrlimit(Resource::RLIMIT_NOFILE, hard, hard) {
				warn!("failed to raise the open file limit from {soft} to {hard}: {e}");
			}
		}
		Ok(_) => {}
		Err(e) => warn!("failed to read the open file limit: {e}"),
	}
}

pub(crate) async fn main_real() -> anyhow::Result<()> {
	let system_conn = Connection::system().await?;
	let helper = SocketHelper {
		fallback: SuidHelper,
	};
	let rofi = RofiPrompter::default();
	register_auth_agent(&system_conn, Agent::new(helper, rofi.clone())).await?;

	let rpc = Rpc::<BifConfig>::new(Address::User);
	serve_prompts(&rpc, rofi);

	gateway::serve(rpc.clone(), &gateway::local_socket()?).await?;

	let _keep_alive = (system_conn, rpc);
	pending().await
}

pub(crate) async fn helpers() -> anyhow::Result<TempDir> {
	let helpers = tempfile::Builder::new().prefix("remowt-path.").tempdir()?;
	let exe = std::env::current_exe()?;
	let askpass_helper = helpers.path().join("remowt-askpass");
	let editor_helper = helpers.path().join("remowt-editor");
	let forward_helper = helpers.path().join("remowt-forward");
	{
		let script = format!(
			"#!/bin/sh\nexec {} ask-pass \"password\" \"$1\"\n",
			sh_quote(&exe.to_string_lossy())
		);
		fs::write(&askpass_helper, script).await?;
		fs::set_permissions(&askpass_helper, Permissions::from_mode(0o755)).await?;
	}
	{
		let script = format!(
			"#!/bin/sh\nexec {} editor \"$1\"\n",
			sh_quote(&exe.to_string_lossy())
		);
		fs::write(&editor_helper, script).await?;
		fs::set_permissions(&editor_helper, Permissions::from_mode(0o755)).await?;
	}
	{
		let script = format!(
			"#!/bin/sh\nexec {} forward \"$@\"\n",
			sh_quote(&exe.to_string_lossy())
		);
		fs::write(&forward_helper, script).await?;
		fs::set_permissions(&forward_helper, Permissions::from_mode(0o755)).await?;
	}

	// Safety: Hoping tokio own threads won't read any of those...
	unsafe {
		prepend_path(helpers.path());
		std::env::set_var("SUDO_ASKPASS", &askpass_helper);
		std::env::set_var("SSH_ASKPASS", &askpass_helper);
		std::env::set_var("SSH_ASKPASS_REQUIRE", "force");
		std::env::set_var("EDITOR", &editor_helper);
		std::env::set_var("VISUAL", &editor_helper);
		std::env::set_var(
			gateway::SOCKET_ENV,
			helpers.path().join(gateway::SOCKET_NAME),
		);
	}
	Ok(helpers)
}

pub(crate) async fn serve_extras(
	rpc: &Rpc<BifConfig>,
	helpers: TempDir,
	privileged: bool,
	local: bool,
) -> anyhow::Result<(TempDir, Option<Connection>)> {
	let user_prompter = PromptEndpointsClient::new(rpc.remote(Address::User));
	gateway::serve(rpc.clone(), &helpers.path().join(gateway::SOCKET_NAME)).await?;

	let polkit_conn = if !privileged && !local {
		let registered = async {
			let conn = Connection::system().await?;
			let helper = SocketHelper {
				fallback: SuidHelper,
			};
			register_auth_agent(&conn, Agent::new(helper, user_prompter)).await?;
			anyhow::Ok(conn)
		}
		.await;
		match registered {
			Ok(conn) => Some(conn),
			Err(e) => {
				warn!("polkit agent unavailable, continuing without it: {e}");
				None
			}
		}
	} else {
		None
	};
	Ok((helpers, polkit_conn))
}

const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

pub(crate) async fn serve_client_socket(
	rpc: Rpc<BifConfig>,
	path: PathBuf,
	cookie_hash: CookieHash,
	link_ended: LinkEnded,
) -> anyhow::Result<()> {
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent).await?;
	}
	let _ = std::fs::remove_file(&path);
	let listener = UnixListener::bind(&path)?;
	adopt_parent_owner(&path).context("handing the client socket to its directory's owner")?;
	let result = client_accept_loop(&rpc, &listener, &cookie_hash, &link_ended).await;
	let _ = std::fs::remove_file(&path);
	result
}

fn adopt_parent_owner(path: &Path) -> io::Result<()> {
	let Some(parent) = path.parent() else {
		return Ok(());
	};
	let parent = std::fs::metadata(parent)?;
	let socket = std::fs::symlink_metadata(path)?;
	if socket.uid() != parent.uid() {
		std::os::unix::fs::lchown(path, Some(parent.uid()), Some(parent.gid()))?;
	}
	Ok(())
}

async fn client_accept_loop(
	rpc: &Rpc<BifConfig>,
	listener: &UnixListener,
	cookie_hash: &CookieHash,
	link_ended: &LinkEnded,
) -> anyhow::Result<()> {
	let mut current: Option<tokio::sync::oneshot::Receiver<()>> = None;
	loop {
		let accepted = match current.as_mut() {
			Some(closed) => tokio::select! {
				_ = closed => None,
				accepted = listener.accept() => Some(accepted),
			},
			None => match tokio::time::timeout(CLIENT_IDLE_TIMEOUT, listener.accept()).await {
				Ok(accepted) => Some(accepted),
				Err(_) => {
					debug!("no client for {CLIENT_IDLE_TIMEOUT:?}, exiting");
					return Ok(());
				}
			},
		};
		let Some(accepted) = accepted else {
			debug!("client disconnected");
			link_ended();
			current = None;
			continue;
		};
		let (mut stream, _) = match accepted {
			Ok(accepted) => accepted,
			Err(e) if current.is_some() => {
				warn!("accepting a client connection failed: {e}");
				continue;
			}
			Err(e) => return Err(e.into()),
		};
		match session_cookie::admit(&mut stream, cookie_hash).await {
			Ok(true) => {}
			Ok(false) => {
				warn!("rejected a client connection with a wrong session cookie");
				continue;
			}
			Err(e) => {
				warn!("client connection handshake failed: {e}");
				continue;
			}
		}
		if current.is_some() {
			debug!("client reconnected, replacing the previous link");
			link_ended();
		} else {
			debug!("client connected");
		}
		let (reader, writer) = stream.into_split();
		let (port, closed) = watched_port(reader, writer);
		rpc.replace_direct(Address::User, port, bifrostlink::Rtt(0));
		current = Some(closed);
	}
}

async fn register_auth_agent<H, P>(conn: &Connection, agent: Agent<H, P>) -> anyhow::Result<()>
where
	H: Helper + Clone + Send + Sync + 'static,
	P: Prompter + Clone + Send + Sync + 'static,
{
	let proxy = zbus_polkit::policykit1::AuthorityProxy::new(conn).await?;
	conn.object_server().at(OBJ_PATH, agent).await?;

	let subject = auth_agent_subject()?;
	proxy
		.register_authentication_agent(&subject, "C", OBJ_PATH)
		.await?;
	debug!(kind = subject.subject_kind, "registered polkit agent");
	Ok(())
}

fn auth_agent_subject() -> anyhow::Result<Subject> {
	let mut details = HashMap::new();
	if let Ok(session_id) = std::env::var("XDG_SESSION_ID") {
		let val: OwnedValue = Str::from(session_id).into();
		details.insert("session-id".to_string(), val);
		return Ok(Subject {
			subject_kind: "unix-session".to_string(),
			subject_details: details,
		});
	}

	details.insert("pid".to_string(), OwnedValue::from(std::process::id()));
	Ok(Subject {
		subject_kind: "unix-process".to_string(),
		subject_details: details,
	})
}

fn sh_quote(s: &str) -> String {
	format!("'{}'", s.replace('\'', "'\\''"))
}

/// Prepend `dir` to the process `PATH`.
///
/// # SAFETY
///
/// Same as `set_var`
unsafe fn prepend_path(dir: &std::path::Path) {
	let value = match std::env::var_os("PATH") {
		Some(existing) => {
			let mut v = dir.as_os_str().to_owned();
			v.push(":");
			v.push(existing);
			v
		}
		None => dir.as_os_str().to_owned(),
	};
	unsafe {
		std::env::set_var("PATH", value);
	}
}
