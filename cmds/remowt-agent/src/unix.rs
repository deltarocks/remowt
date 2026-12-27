use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs::Permissions;
use std::future::pending;
use std::io;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use bifrostlink::Rpc;
use bifrostlink::hello::Methods;
use remowt_link_shared::link::{self, KeyPair, PublicKey, Responder, key_to_hex};
use remowt_link_shared::port::watched_port;
use remowt_link_shared::{Address, BifConfig, gateway};
use remowt_polkit_shared::{Identity, PidDisplay};
use remowt_ui_prompt::bifrost::{PromptEndpointsClient, serve_prompts};
use remowt_ui_prompt::desktop::DesktopPrompter;
use remowt_ui_prompt::{Detail, PrependSourcePrompter, Prompt, Prompter, Source};
use tempfile::TempDir;
use tokio::fs;
use tokio::net::UnixListener;
use tokio::task::AbortHandle;
use tokio::time::timeout;
use tracing::{debug, trace, warn};
use uuid::Uuid;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str};
use zbus::{Connection, interface};
use zbus_polkit::policykit1::Subject;

use crate::helper::{Helper, SocketHelper, SuidHelper};

const ANSWER_LIMIT: Duration = Duration::from_secs(5 * 60);
const CLIENT_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum AuthError {
	#[zbus(error)]
	ZBus(zbus::Error),
	Failed(String),
	Cancelled(String),
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(crate) struct Program {
	pub client: Option<u32>,
}

#[cfg(target_os = "linux")]
type Programs = Arc<Mutex<HashMap<u32, Program>>>;

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct BusSession {
	name: String,
	programs: Programs,
}

#[cfg(target_os = "linux")]
pub(crate) struct ProcessAgents {
	authority: zbus_polkit::policykit1::AuthorityProxy<'static>,
	subjects: tokio::sync::Mutex<HashMap<u32, Subject>>,
}

#[cfg(target_os = "linux")]
impl ProcessAgents {
	pub async fn new(
		conn: Connection,
		rpc: Rpc<BifConfig>,
		name: String,
		programs: Programs,
	) -> anyhow::Result<Self> {
		let helper = SocketHelper {
			fallback: SuidHelper,
		};
		let prompter = PromptEndpointsClient::new(rpc.remote(Address::User));
		let mut agent = Agent::new(helper, prompter, Some(rpc));
		agent.session = Some(BusSession { name, programs });
		conn.object_server().at(OBJ_PATH, agent).await?;
		Ok(Self {
			authority: zbus_polkit::policykit1::AuthorityProxy::new(&conn).await?,
			subjects: tokio::sync::Mutex::default(),
		})
	}

	pub async fn register(&self, pid: u32) -> anyhow::Result<()> {
		let subject = Subject::new_for_owner(pid, None, None)?;
		self.authority
			.register_authentication_agent(&subject, "C", OBJ_PATH)
			.await?;
		self.subjects.lock().await.insert(pid, subject);
		Ok(())
	}

	pub async fn unregister(&self, pid: u32) {
		let Some(subject) = self.subjects.lock().await.remove(&pid) else {
			return;
		};
		if let Err(e) = self
			.authority
			.unregister_authentication_agent(&subject, OBJ_PATH)
			.await
		{
			debug!("polkit keeps the agent of process {pid}: {e}");
		}
	}
}

struct CancelTaskOnDrop {
	tasks: Arc<Mutex<HashMap<String, AbortHandle>>>,
	handle: String,
}
impl Drop for CancelTaskOnDrop {
	fn drop(&mut self) {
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
	client: Option<Rpc<BifConfig>>,
	limit: Duration,
	#[cfg(target_os = "linux")]
	session: Option<BusSession>,
}
impl<H, P> Agent<H, P> {
	fn new(helper: H, prompter: P, client: Option<Rpc<BifConfig>>) -> Self {
		Agent {
			tasks: Arc::new(Mutex::new(HashMap::new())),
			helper,
			prompter,
			client,
			limit: ANSWER_LIMIT,
			#[cfg(target_os = "linux")]
			session: None,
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
	) -> Result<(), AuthError> {
		debug!("begin auth");
		if let Some(client) = &self.client {
			let reached = timeout(CLIENT_LIMIT, client.wait_for_connection_to(Address::User)).await;
			if !matches!(reached, Ok(Ok(()))) {
				warn!("no client to answer polkit");
				return Err(AuthError::Failed("no client is connected".to_owned()));
			}
		}
		let mut task = {
			let helper = self.helper.clone();
			let prompter = self.prompter.clone();
			let cookie = cookie.clone();
			let mut source = vec![Source(Cow::Borrowed("polkit agent"))];
			#[cfg(target_os = "linux")]
			if let Some(session) = &self.session {
				source.insert(0, Source(Cow::Owned(session.name.clone())));
				if let Some(subject) = details.get_mut("polkit.subject-pid") {
					let programs = session.programs.lock().expect("not poisoned");
					let relayed = subject.parse().ok().and_then(|pid| programs.get(&pid));
					if let Some(Program { client }) = relayed {
						*subject = client.map(|pid| pid.to_string()).unwrap_or_default();
					}
				}
			}
			tokio::task::spawn(async move {
				trace!("conversation task");
				let mut shown = vec![detail("Action", action_id)];
				for (label, key) in [
					("Caller", "polkit.caller-pid"),
					("Subject", "polkit.subject-pid"),
				] {
					if let Some(pid) = details.remove(key) {
						let process = match pid.parse::<u32>() {
							Ok(pid) => PidDisplay(pid).to_string(),
							Err(_) => "<invalid pid>".to_owned(),
						};
						shown.push(detail(label, process));
					}
				}
				let mut prompter = PrependSourcePrompter {
					source,
					message,
					details: shown,
					request: Some(Uuid::new_v4().to_string()),
					prompter,
				};

				let identity_displays: Vec<String> =
					identities.iter().map(|v| v.to_string()).collect();
				let identity_displays: Vec<&str> =
					identity_displays.iter().map(|v| v.as_str()).collect();
				debug!("choose identity");
				let choosen_identity = match identity_displays.len() {
					0 => {
						return Err(AuthError::Failed(
							"no identity to authenticate as".to_owned(),
						));
					}
					1 => 0,
					_ => prompter
						.prompt_enum(
							&Prompt::new("Identity")
								.message("Select identity to use for polkit authorization"),
							&identity_displays,
						)
						.await
						.map_err(prompt_err)?,
				};
				debug!("identity chosen");
				let Some(identity) = identities.get(choosen_identity as usize) else {
					return Err(AuthError::Failed("no such identity".to_owned()));
				};

				prompter
					.details
					.push(detail("Identity", identity.to_string()));

				prompter.source.push(Source(Cow::Borrowed("polkit daemon")));

				helper
					.help_me(&cookie, prompter, identity.clone())
					.await
					.map_err(|e| match e.downcast::<remowt_ui_prompt::Error>() {
						Ok(e) => prompt_err(e),
						Err(e) => AuthError::Failed(e.to_string()),
					})?;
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
		let _cancel_guard = CancelTaskOnDrop {
			tasks: self.tasks.clone(),
			handle: cookie,
		};

		let result = match timeout(self.limit, &mut task).await {
			Ok(Ok(result)) => result,
			Ok(Err(_)) => Err(AuthError::Cancelled("polkit cancelled it".to_owned())),
			Err(_) => Err(AuthError::Failed(format!(
				"no answer after {:?}",
				self.limit
			))),
		};
		if let Err(e) = &result {
			warn!("polkit authentication failed: {e}");
		}
		result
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

fn detail(label: &str, value: String) -> Detail {
	Detail {
		label: label.to_owned(),
		value,
	}
}

fn prompt_err(value: remowt_ui_prompt::Error) -> AuthError {
	use remowt_ui_prompt::Error;
	match value {
		Error::Cancelled(_) => AuthError::Cancelled("input was cancelled".to_owned()),
		Error::Rpc(e) => AuthError::Failed(format!("remote error occured: {e}")),
		Error::Codec(e) => AuthError::Failed(format!("message could not be coded: {e}")),
		Error::InputFailed(e) => AuthError::Failed(e.message),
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
	let prompter = DesktopPrompter::default();
	let agent = Agent::new(helper, prompter.clone(), None);
	register_auth_agent(&system_conn, agent, &desktop_subject()?).await?;

	let rpc = Rpc::<BifConfig>::new(Address::User);
	serve_prompts(&rpc, prompter);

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
	login_session: bool,
) -> anyhow::Result<(TempDir, Option<Connection>)> {
	let user_prompter = PromptEndpointsClient::new(rpc.remote(Address::User));
	gateway::serve(rpc.clone(), &helpers.path().join(gateway::SOCKET_NAME)).await?;

	let polkit_conn = if !privileged && !local {
		let registered = async {
			let conn = Connection::system().await?;
			let helper = SocketHelper {
				fallback: SuidHelper,
			};
			let subject = own_subject(&conn, login_session).await?;
			let agent = Agent::new(helper, user_prompter, Some(rpc.clone()));
			register_auth_agent(&conn, agent, &subject).await?;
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
	client_key: PublicKey,
) -> anyhow::Result<()> {
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent).await?;
	}
	let _ = std::fs::remove_file(&path);
	let listener = UnixListener::bind(&path)?;
	adopt_parent_owner(&path).context("handing the client socket to its directory's owner")?;
	let key = KeyPair::generate();
	writeln!(io::stdout(), "{}", key_to_hex(&key.public())).context("saying the key")?;
	let methods = Methods::new().method(Responder::new(key, move |key| *key == client_key));
	let result = client_accept_loop(&rpc, &listener, &methods).await;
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
	methods: &Methods,
) -> anyhow::Result<()> {
	let mut current: Option<tokio::sync::oneshot::Receiver<()>> = None;
	loop {
		let accepted = match current.as_mut() {
			Some(closed) => tokio::select! {
				_ = closed => None,
				accepted = listener.accept() => Some(accepted),
			},
			None => match timeout(CLIENT_IDLE_TIMEOUT, listener.accept()).await {
				Ok(accepted) => Some(accepted),
				Err(_) => {
					debug!("no client for {CLIENT_IDLE_TIMEOUT:?}, exiting");
					return Ok(());
				}
			},
		};
		let Some(accepted) = accepted else {
			debug!("client disconnected");
			current = None;
			continue;
		};
		let (stream, _) = match accepted {
			Ok(accepted) => accepted,
			Err(e) if current.is_some() => {
				warn!("accepting a client connection failed: {e}");
				continue;
			}
			Err(e) => return Err(e.into()),
		};
		let (reader, writer) = stream.into_split();
		let (port, closed) = watched_port(reader, writer);
		let link = match link::accept(port, methods, &rpc.me(), &Address::User).await {
			Ok(link) => link,
			Err(e) => {
				warn!("no link to a client: {e}");
				continue;
			}
		};
		if current.is_some() {
			debug!("client reconnected, replacing the previous link");
		} else {
			debug!("client connected");
		}
		rpc.replace_link(link, bifrostlink::Rtt(0))?;
		current = Some(closed);
	}
}

async fn register_auth_agent<H, P>(
	conn: &Connection,
	agent: Agent<H, P>,
	subject: &Subject,
) -> anyhow::Result<()>
where
	H: Helper + Clone + Send + Sync + 'static,
	P: Prompter + Clone + Send + Sync + 'static,
{
	let proxy = zbus_polkit::policykit1::AuthorityProxy::new(conn).await?;
	conn.object_server().at(OBJ_PATH, agent).await?;

	proxy
		.register_authentication_agent(subject, "C", OBJ_PATH)
		.await?;
	debug!(kind = subject.subject_kind, "registered polkit agent");
	Ok(())
}

fn session_subject(id: String) -> Subject {
	let id: OwnedValue = Str::from(id).into();
	Subject {
		subject_kind: "unix-session".to_owned(),
		subject_details: HashMap::from([("session-id".to_owned(), id)]),
	}
}

fn process_subject() -> anyhow::Result<Subject> {
	Ok(Subject::new_for_owner(std::process::id(), None, None)?)
}

fn desktop_subject() -> anyhow::Result<Subject> {
	match std::env::var("XDG_SESSION_ID") {
		Ok(id) => Ok(session_subject(id)),
		Err(_) => process_subject(),
	}
}

async fn own_subject(conn: &Connection, login_session: bool) -> anyhow::Result<Subject> {
	if login_session {
		match session_without_seat(conn).await {
			Ok(Some(id)) => return Ok(session_subject(id)),
			Ok(None) => warn!("the login session has a seat, answering polkit for the agent only"),
			Err(e) => warn!("no login session, answering polkit for the agent only: {e}"),
		}
	}
	process_subject()
}

async fn session_without_seat(conn: &Connection) -> zbus::Result<Option<String>> {
	const LOGIND: &str = "org.freedesktop.login1";
	let manager = zbus::Proxy::new(
		conn,
		LOGIND,
		"/org/freedesktop/login1",
		"org.freedesktop.login1.Manager",
	)
	.await?;
	let path: OwnedObjectPath = manager.call("GetSessionByPID", &std::process::id()).await?;
	let session = zbus::Proxy::new(conn, LOGIND, path, "org.freedesktop.login1.Session").await?;
	let (seat, _): (String, OwnedObjectPath) = session.get_property("Seat").await?;
	if !seat.is_empty() {
		return Ok(None);
	}
	session.get_property("Id").await.map(Some)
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

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicU8, Ordering};

	use remowt_link_shared::ConnId;
	use remowt_link_shared::generated::remowt::prompt::Cancelled;
	use tokio::time::Instant;

	use super::*;

	#[derive(Clone)]
	struct AskingHelper;
	impl Helper for AskingHelper {
		async fn help_me<P: Prompter + Send + Sync + 'static>(
			&self,
			_cookie: &str,
			prompt: P,
			_identity: Identity,
		) -> anyhow::Result<()> {
			let answer = prompt.prompt_text(&Prompt::new("Password"), false).await?;
			anyhow::ensure!(answer == "right", "helper reported failure");
			Ok(())
		}
	}

	#[derive(Clone)]
	enum Person {
		Answers(&'static str),
		Cancels,
		Chooses(u32),
		Away(Arc<AtomicU8>),
	}

	const WAITING: u8 = 0;
	const OPEN: u8 = 1;
	const CLOSED: u8 = 2;

	struct Closed(Arc<AtomicU8>);
	impl Drop for Closed {
		fn drop(&mut self) {
			self.0.store(CLOSED, Ordering::SeqCst);
		}
	}

	impl Prompter for Person {
		async fn prompt_enum(&self, _: &Prompt, _: &[&str]) -> remowt_ui_prompt::Result<u32> {
			match self {
				Person::Chooses(index) => Ok(*index),
				_ => Ok(0),
			}
		}

		async fn prompt_text(&self, _: &Prompt, _: bool) -> remowt_ui_prompt::Result<String> {
			match self {
				Person::Answers(answer) => Ok((*answer).to_owned()),
				Person::Cancels => Err(Cancelled {}.into()),
				Person::Chooses(_) => Ok("right".to_owned()),
				Person::Away(state) => {
					state.store(OPEN, Ordering::SeqCst);
					let _closed = Closed(state.clone());
					pending().await
				}
			}
		}

		async fn display_text(&self, _: &Prompt, _: bool) -> remowt_ui_prompt::Result<()> {
			Ok(())
		}
	}

	fn identity() -> Identity {
		Identity {
			kind: "unix-user".to_owned(),
			details: HashMap::from([("uid".to_owned(), OwnedValue::from(0u32))]),
		}
	}

	async fn begin<P: Prompter + Clone + Send + Sync + 'static>(
		agent: &Agent<AskingHelper, P>,
		identities: Vec<Identity>,
	) -> Result<(), AuthError> {
		agent
			.begin_authentication(
				"rocks.delta.test".to_owned(),
				"Test".to_owned(),
				String::new(),
				BTreeMap::new(),
				"cookie".to_owned(),
				identities,
			)
			.await
	}

	fn agent(person: Person) -> Agent<AskingHelper, Person> {
		Agent::new(AskingHelper, person, None)
	}

	#[tokio::test]
	async fn the_outcome_reaches_polkit() {
		let right = begin(&agent(Person::Answers("right")), vec![identity()]).await;
		assert!(right.is_ok(), "{right:?}");
		let wrong = begin(&agent(Person::Answers("wrong")), vec![identity()]).await;
		assert!(matches!(wrong, Err(AuthError::Failed(_))), "{wrong:?}");
		let cancelled = begin(&agent(Person::Cancels), vec![identity()]).await;
		assert!(
			matches!(cancelled, Err(AuthError::Cancelled(_))),
			"{cancelled:?}"
		);
	}

	#[derive(Clone, Default)]
	struct Records(Arc<Mutex<Vec<Option<String>>>>);
	impl Prompter for Records {
		async fn prompt_enum(&self, prompt: &Prompt, _: &[&str]) -> remowt_ui_prompt::Result<u32> {
			self.0.lock().expect("lock").push(prompt.request.clone());
			Ok(1)
		}

		async fn prompt_text(&self, prompt: &Prompt, _: bool) -> remowt_ui_prompt::Result<String> {
			self.0.lock().expect("lock").push(prompt.request.clone());
			Ok("right".to_owned())
		}

		async fn display_text(&self, _: &Prompt, _: bool) -> remowt_ui_prompt::Result<()> {
			Ok(())
		}
	}

	#[tokio::test]
	async fn the_prompts_of_one_request_share_its_id() {
		let records = Records::default();
		let agent = Agent::new(AskingHelper, records.clone(), None);
		for _ in 0..2 {
			let result = begin(&agent, vec![identity(), identity()]).await;
			assert!(result.is_ok(), "{result:?}");
		}
		let asked = records.0.lock().expect("lock").clone();
		assert_eq!(asked.len(), 4);
		assert!(asked[0].is_some());
		assert_eq!(asked[0], asked[1]);
		assert_eq!(asked[2], asked[3]);
		assert_ne!(asked[0], asked[2]);
		assert!(!asked.contains(&Some("cookie".to_owned())));
	}

	#[tokio::test]
	async fn a_choice_that_was_not_offered_fails() {
		let agent = agent(Person::Chooses(2));
		let chosen = begin(&agent, vec![identity(), identity()]).await;
		assert!(matches!(chosen, Err(AuthError::Failed(_))), "{chosen:?}");
		let nobody = begin(&agent, vec![]).await;
		assert!(matches!(nobody, Err(AuthError::Failed(_))), "{nobody:?}");
	}

	#[tokio::test]
	async fn a_prompt_nobody_answers_ends() {
		let state = Arc::new(AtomicU8::new(WAITING));
		let mut agent = agent(Person::Away(state.clone()));
		agent.limit = Duration::from_millis(50);
		let result = begin(&agent, vec![identity()]).await;
		assert!(matches!(result, Err(AuthError::Failed(_))), "{result:?}");
		assert!(agent.tasks.lock().expect("lock").is_empty());
		tokio::task::yield_now().await;
		assert_eq!(state.load(Ordering::SeqCst), CLOSED);
	}

	#[tokio::test]
	async fn polkit_can_cancel_a_prompt() {
		let state = Arc::new(AtomicU8::new(WAITING));
		let agent = agent(Person::Away(state.clone()));
		let cancel = async {
			while state.load(Ordering::SeqCst) != OPEN {
				tokio::task::yield_now().await;
			}
			agent.cancel_authentication("cookie").await
		};
		let (result, cancelled) = tokio::join!(begin(&agent, vec![identity()]), cancel);
		assert!(cancelled.is_ok());
		assert!(matches!(result, Err(AuthError::Cancelled(_))), "{result:?}");
		assert_eq!(state.load(Ordering::SeqCst), CLOSED);
	}

	#[tokio::test(start_paused = true)]
	async fn without_a_client_it_fails_soon() {
		let rpc = Rpc::<BifConfig>::new(Address::Agent(ConnId::generate()));
		let agent = Agent::new(AskingHelper, Person::Answers("right"), Some(rpc));
		let started = Instant::now();
		let result = begin(&agent, vec![identity()]).await;
		assert!(matches!(result, Err(AuthError::Failed(_))), "{result:?}");
		assert!(started.elapsed() <= CLIENT_LIMIT + Duration::from_secs(1));
	}
}
