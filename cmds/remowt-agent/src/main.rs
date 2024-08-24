use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::future;
use std::io::{stdout, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use bifrostlink::{AddressT, Rpc};
use bifrostlink_ports::unix_socket::from_socket;
use clap::Parser;
use polkit_shared::{emphasize, BackendRequest, Identity, PidDisplay};
use remowt_link_shared::Address;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::runtime::Runtime;
use tokio::task::AbortHandle;
use tracing::{info, trace};
use ui_prompt::rofi::RofiPrompter;
use ui_prompt::{PrependSourcePrompter, Prompter, Source};
use zbus::fdo;
use zbus::zvariant::{OwnedValue, Str};
use zbus::{interface, proxy, Connection};
use zbus_polkit::policykit1::Subject;

use self::helper::{Helper, SuidHelper};

pub mod helper;

struct CancelTaskOnDrop {
	tasks: Arc<Mutex<HashMap<String, AbortHandle>>>,
	handle: String,
}
impl Drop for CancelTaskOnDrop {
	fn drop(&mut self) {
		info!("cancel on drop");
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

struct Agent<H> {
	tasks: Arc<Mutex<HashMap<String, AbortHandle>>>,
	helper: H,
}
impl<H> Agent<H> {
	fn new(helper: H) -> Self {
		Agent {
			tasks: Arc::new(Mutex::new(HashMap::new())),
			helper,
		}
	}
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl<H> Agent<H>
where
	H: Helper + Clone + Send + Sync + 'static,
{
	/// BeginAuthentication method
	#[allow(clippy::too_many_arguments)]
	async fn begin_authentication(
		&self,
		action_id: String,
		message: String,
		icon_name: String,
		mut details: BTreeMap<String, String>,
		cookie: String,
		identities: Vec<Identity>,
	) -> zbus::fdo::Result<()> {
		use std::fmt::Write;
		info!("begin auth");
		let _cancel_guard = Arc::new(OnceLock::new());
		let task = {
			let helper = self.helper.clone();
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
					prompter: RofiPrompter,
				};

				let identity_displays: Vec<String> =
					identities.iter().map(|v| v.to_string()).collect();
				let identity_displays: Vec<&str> =
					identity_displays.iter().map(|v| v.as_str()).collect();
				info!("choose identity");
				let choosen_identity = match identity_displays.len() {
					0 => {
						return Err(fdo::Error::AuthFailed(
							"no identity to authenticate as".to_owned(),
						))
					}
					1 => 0,
					_ => {
						prompter
							.prompt_enum(
								"Identity",
								"Select identity to use for polkit authorization",
								&identity_displays,
								&[],
							)
							.await?
					}
				};
				info!("identity chosen");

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
		info!("abort handle stored");
		let _ = _cancel_guard.set(CancelTaskOnDrop {
			tasks: self.tasks.clone(),
			handle: cookie.clone(),
		});

		let _ = task.await;

		Ok(())
	}

	/// CancelAuthentication method
	async fn cancel_authentication(&self, cookie: &str) -> zbus::fdo::Result<()> {
		info!("auth cancelled");
		if let Some(abort) = self.tasks.lock().unwrap().remove(cookie) {
			info!("abort handle found");
			abort.abort();
		}
		// debug!("Authentication cancled ! {cookie}");
		Ok(())
	}
}

const OBJ_PATH: &str = "/org/freedesktop/PolicyKit1/AuthenticationAgent";

#[proxy(
	interface = "lach.PolkitHelper",
	default_service = "lach.polkit.helper1",
	default_path = "/lach/PolkitHelper"
)]
trait PolkitHelper {
	fn init_conversation(&self, request: BackendRequest) -> zbus::Result<()>;
}

#[derive(Parser)]
enum Opts {
	Agent,
	AskPass {
		description: String,
	},
	RealAgent {
		#[arg(long)]
		path: PathBuf,
	},
}

fn main() -> anyhow::Result<()> {
	tracing_subscriber::fmt::init();
	let opts = Opts::parse();

	let runtime = Runtime::new()?;

	match opts {
		Opts::Agent => {
			// TODO: Setup env, directories with various things...
			runtime.block_on(main_agent())
		}
		Opts::AskPass { description } => runtime.block_on(main_askpass(description)),
		Opts::RealAgent { path } => runtime.block_on(main_real_agent(path)),
	}
}
async fn main_real_agent(path: PathBuf) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(path).await?;
    stream.write_all(b"REMOWT_HELLO\0").await?;
    let mut buf = [0u8; 12];
    stream.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"REMOWT_EHLO\0");
    let port = from_socket(stream);
    let rpc = Rpc::<Address, remowt_link_shared::Error>::new(Address::Agent);
    rpc.add_direct(Address::User, port, bifrostlink::Rtt(0));
    Ok(())
}

async fn main_agent() -> anyhow::Result<()> {
	trace!("started");
	let conn = Connection::system().await?;

	let proxy = zbus_polkit::policykit1::AuthorityProxy::new(&conn).await?;
	conn.object_server()
		.at(OBJ_PATH, Agent::new(SuidHelper))
		.await?;

	let session_id = std::env::var("XDG_SESSION_ID")?;
	let mut details = HashMap::new();
	let val: OwnedValue = {
		let wrapped: Str<'_> = session_id.into();
		wrapped.into()
	};
	details.insert("session-id".to_string(), val);
	proxy
		.register_authentication_agent(
			&Subject {
				subject_kind: "unix-session".to_string(),
				subject_details: details,
			},
			"C",
			OBJ_PATH,
		)
		.await?;
	future::pending().await
}

async fn main_askpass(description: String) -> anyhow::Result<()> {
	let password = RofiPrompter
		.prompt_text(false, &description, "SSH password request", &[])
		.await?;
	stdout().lock().write_all(password.as_bytes())?;
	future::pending().await
}
