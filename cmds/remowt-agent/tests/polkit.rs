#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use remowt_endpoints::pty::{PtyClient, ShellSpec};
use remowt_endpoints::subprocess::{EnvVar, LinkedClient, SpawnSpec, StderrSpec, StdioSpec};
use remowt_link_shared::BifConfig;
use remowt_link_shared::generated::remowt::{elevation, system_bus};
use remowt_link_shared::prompt::Prompt;
use remowt_ui_prompt::bifrost::serve_prompts;
use remowt_ui_prompt::{Prompter, Result as PromptResult};
use session::{Agent, Runtime, STEP};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::timeout;
use zbus::message::Header;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant, interface};

#[allow(dead_code)]
mod session;

const DESKTOP: &str = "19";
const LOGIN: &str = "42";
const SESSION: &str = "/org/freedesktop/login1/session/own";

type Subject = (String, HashMap<String, OwnedVariant>);

struct Registration {
	sender: String,
	subject: Subject,
	path: String,
}

struct Authority {
	registered: mpsc::UnboundedSender<Registration>,
	unregistered: mpsc::UnboundedSender<u32>,
}

#[interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Authority {
	async fn register_authentication_agent(
		&self,
		#[zbus(header)] header: Header<'_>,
		subject: Subject,
		_locale: String,
		path: String,
	) {
		let sender = header.sender().expect("a sender").to_string();
		let _ = self.registered.send(Registration {
			sender,
			subject,
			path,
		});
	}

	async fn unregister_authentication_agent(&self, subject: Subject, _path: String) {
		let _ = self.unregistered.send(process(&subject));
	}
}

struct Started {
	sender: String,
	interactive: bool,
	unit: String,
	properties: HashMap<String, OwnedVariant>,
}

struct Systemd {
	version: &'static str,
	started: Option<mpsc::UnboundedSender<Started>>,
}

#[interface(name = "org.freedesktop.systemd1.Manager")]
impl Systemd {
	#[zbus(property)]
	async fn version(&self) -> String {
		self.version.to_owned()
	}

	async fn start_transient_unit(
		&self,
		#[zbus(header)] header: Header<'_>,
		unit: String,
		_mode: String,
		properties: Vec<(String, OwnedVariant)>,
		_aux: Vec<(String, Vec<(String, OwnedVariant)>)>,
	) -> zbus::fdo::Result<OwnedObjectPath> {
		let Some(started) = &self.started else {
			return Err(zbus::fdo::Error::AccessDenied("refused".to_owned()));
		};
		let flags = header.primary().flags();
		let _ = started.send(Started {
			sender: header.sender().expect("a sender").to_string(),
			interactive: flags.contains(zbus::message::Flags::ALLOW_INTERACTIVE_AUTH),
			unit,
			properties: properties.into_iter().collect(),
		});
		Ok("/job".try_into().expect("a path"))
	}
}

struct Reader;

#[interface(name = "rocks.delta.Reader")]
impl Reader {
	async fn read(&self, file: zbus::OwnedFd) -> String {
		let mut file = std::fs::File::from(std::os::fd::OwnedFd::from(file));
		let mut text = String::new();
		std::io::Read::read_to_string(&mut file, &mut text).expect("read");
		text
	}
}

struct Logind {
	known: bool,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl Logind {
	#[zbus(name = "GetSessionByPID")]
	async fn get_session_by_pid(&self, _pid: u32) -> zbus::fdo::Result<OwnedObjectPath> {
		if self.known {
			Ok(SESSION.try_into().expect("a path"))
		} else {
			Err(zbus::fdo::Error::Failed("no session".to_owned()))
		}
	}
}

struct LoginSession {
	seat: &'static str,
}

#[interface(name = "org.freedesktop.login1.Session")]
impl LoginSession {
	#[zbus(property)]
	async fn id(&self) -> String {
		LOGIN.to_owned()
	}

	#[zbus(property)]
	async fn seat(&self) -> (String, OwnedObjectPath) {
		(self.seat.to_owned(), "/".try_into().expect("a path"))
	}
}

struct Machine {
	bus: Child,
	address: String,
	connection: Connection,
	registered: mpsc::UnboundedReceiver<Registration>,
	unregistered: mpsc::UnboundedReceiver<u32>,
	runtime: Runtime,
}

impl Machine {
	async fn start(seat: Option<&'static str>) -> Self {
		Self::start_in(Runtime::new(), seat).await
	}

	async fn start_in(runtime: Runtime, seat: Option<&'static str>) -> Self {
		let config = runtime.path().join("system.conf");
		let socket = runtime.path().join("system");
		std::fs::write(
			&config,
			format!(
				r#"<busconfig>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>"#,
				socket.display()
			),
		)
		.expect("config");
		let mut bus = Command::new("dbus-daemon")
			.args(["--nofork", "--nopidfile", "--print-address=1"])
			.arg("--config-file")
			.arg(&config)
			.stdout(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.expect("dbus-daemon starts");
		let mut address = String::new();
		BufReader::new(bus.stdout.take().expect("piped"))
			.read_line(&mut address)
			.await
			.expect("an address");
		let address = address.trim().to_owned();
		let (tx, registered) = mpsc::unbounded_channel();
		let (gone, unregistered) = mpsc::unbounded_channel();
		let authority = Authority {
			registered: tx,
			unregistered: gone,
		};
		let logind = Logind {
			known: seat.is_some(),
		};
		let login = LoginSession {
			seat: seat.unwrap_or_default(),
		};
		let connection = zbus::connection::Builder::address(address.as_str())
			.serve_at("/org/freedesktop/PolicyKit1/Authority", authority)
			.serve_at("/org/freedesktop/login1", logind)
			.serve_at(SESSION, login)
			.serve_at("/reader", Reader)
			.name("org.freedesktop.PolicyKit1")
			.name("org.freedesktop.login1")
			.build()
			.await
			.expect("connected");
		Self {
			bus,
			address,
			connection,
			registered,
			unregistered,
			runtime,
		}
	}

	async fn agent(&self, role: &[&str]) -> Agent {
		agent_of(&self.address, role, &self.runtime).await
	}

	async fn registration(&mut self) -> Registration {
		timeout(STEP, self.registered.recv())
			.await
			.expect("in time")
			.expect("registered")
	}

	async fn begin(&self, registration: &Registration) -> zbus::Result<()> {
		self.begin_for(registration, HashMap::new()).await
	}

	async fn begin_for(
		&self,
		registration: &Registration,
		details: HashMap<&str, String>,
	) -> zbus::Result<()> {
		let identity = (
			"unix-user",
			HashMap::from([("uid", Variant::from(nix::unistd::getuid().as_raw()))]),
		);
		let body = (
			"rocks.delta.test",
			"Test",
			"",
			details,
			"cookie",
			vec![identity.clone(), identity],
		);
		let call = self.connection.call_method(
			Some(registration.sender.as_str()),
			registration.path.as_str(),
			Some("org.freedesktop.PolicyKit1.AuthenticationAgent"),
			"BeginAuthentication",
			&body,
		);
		timeout(STEP, call).await.expect("an answer").map(drop)
	}
}

async fn agent_of(address: &str, role: &[&str], runtime: &Runtime) -> Agent {
	let mut command = Command::new(env!("CARGO_BIN_EXE_remowt-agent"));
	command
		.env("DBUS_SYSTEM_BUS_ADDRESS", address)
		.env("XDG_SESSION_ID", DESKTOP);
	Agent::start_as(command, role, runtime.path()).await
}

fn process((kind, details): &Subject) -> u32 {
	assert_eq!(kind, "unix-process");
	u32::try_from(details["pid"].try_clone().expect("a pid")).expect("a number")
}

fn process_of(registration: &Registration) -> u32 {
	process(&registration.subject)
}

fn error_name(result: zbus::Result<()>) -> String {
	match result {
		Err(zbus::Error::MethodError(name, _, _)) => name.to_string(),
		other => panic!("{other:?}"),
	}
}

fn assert_only_itself(registration: &Registration, agent: &Agent) {
	assert_eq!(Some(process(&registration.subject)), agent.process.id());
}

struct Refuses;
impl Prompter for Refuses {
	async fn prompt_enum(&self, _: &Prompt, _: &[&str]) -> PromptResult<u32> {
		Err(remowt_link_shared::generated::remowt::prompt::Cancelled {}.into())
	}

	async fn prompt_text(&self, _: &Prompt, _: bool) -> PromptResult<String> {
		unreachable!("no identity was chosen")
	}

	async fn display_text(&self, _: &Prompt, _: bool) -> PromptResult<()> {
		Ok(())
	}
}

#[tokio::test]
async fn an_inherited_desktop_session_is_left_alone() {
	let mut machine = Machine::start(Some("")).await;
	let agent = machine.agent(&[]).await;
	assert_only_itself(&machine.registration().await, &agent);
}

#[tokio::test]
async fn a_login_session_of_its_own_is_answered_for() {
	let mut machine = Machine::start(Some("")).await;
	let _agent = machine.agent(&["--login-session"]).await;
	let (kind, details) = machine.registration().await.subject;
	assert_eq!(kind, "unix-session");
	let id = String::try_from(details["session-id"].try_clone().expect("an id"));
	assert_eq!(id.expect("text"), LOGIN);
}

#[tokio::test]
async fn a_session_with_a_seat_or_none_leaves_the_agent_itself() {
	for seat in [Some("seat0"), None] {
		let mut machine = Machine::start(seat).await;
		let agent = machine.agent(&["--login-session"]).await;
		assert_only_itself(&machine.registration().await, &agent);
	}
}

#[tokio::test]
async fn a_client_that_does_not_serve_prompts_fails_the_request() {
	let mut machine = Machine::start(None).await;
	let _agent = machine.agent(&[]).await;
	let registration = machine.registration().await;
	assert_eq!(
		error_name(machine.begin(&registration).await),
		"org.freedesktop.PolicyKit1.Error.Failed"
	);
}

#[tokio::test]
async fn a_refusing_client_cancels_the_request() {
	let mut machine = Machine::start(None).await;
	let agent = machine.agent(&[]).await;
	serve_prompts(&agent.rpc, Refuses);
	let registration = machine.registration().await;
	assert_eq!(
		error_name(machine.begin(&registration).await),
		"org.freedesktop.PolicyKit1.Error.Cancelled"
	);
}

struct Tells(mpsc::UnboundedSender<Prompt>);
impl Prompter for Tells {
	async fn prompt_enum(&self, prompt: &Prompt, _: &[&str]) -> PromptResult<u32> {
		let _ = self.0.send(prompt.clone());
		Err(remowt_link_shared::generated::remowt::prompt::Cancelled {}.into())
	}

	async fn prompt_text(&self, _: &Prompt, _: bool) -> PromptResult<String> {
		unreachable!("no identity was chosen")
	}

	async fn display_text(&self, _: &Prompt, _: bool) -> PromptResult<()> {
		Ok(())
	}
}

fn system_bus(agent: &Agent) -> system_bus::service::Client<BifConfig> {
	system_bus::service::Client::new(agent.rpc.remote(agent.address.clone()))
}

fn bus_of(session: &system_bus::Session) -> String {
	assert_eq!(session.env.len(), 1);
	assert_eq!(session.env[0].key, "DBUS_SYSTEM_BUS_ADDRESS");
	session.env[0].value.clone()
}

async fn connect(address: &str) -> Connection {
	let connected = zbus::connection::Builder::address(address).build();
	timeout(STEP, connected)
		.await
		.expect("in time")
		.expect("connected")
}

async fn seen_as(machine: &Machine, client: &Connection) -> u32 {
	let names = zbus::fdo::DBusProxy::new(&machine.connection)
		.await
		.expect("proxy");
	let name = client.unique_name().expect("a name").as_str();
	names
		.get_connection_unix_process_id(name.try_into().expect("a name"))
		.await
		.expect("a pid")
}

#[tokio::test]
async fn a_session_is_answered_for_by_its_own_bus() {
	let mut machine = Machine::start(None).await;
	let agent = machine.agent(&["--local"]).await;
	let (tx, mut prompts) = mpsc::unbounded_channel();
	serve_prompts(&agent.rpc, Tells(tx));
	let bus = system_bus(&agent);
	let session = bus.ensure("one".to_owned()).await.expect("a session");
	let again = bus.ensure("one".to_owned()).await.expect("a session");
	assert_eq!(session, again);

	let client = connect(&bus_of(&session)).await;
	let registration = machine.registration().await;
	let relay = process(&registration.subject);
	assert_eq!(seen_as(&machine, &client).await, relay);
	assert_ne!(Some(relay), agent.process.id());

	let (mut write, read) = {
		let (read, write) = std::io::pipe().expect("a pipe");
		(write, std::os::fd::OwnedFd::from(read))
	};
	std::io::Write::write_all(&mut write, b"through").expect("written");
	drop(write);
	let answer = client
		.call_method(
			Some("org.freedesktop.PolicyKit1"),
			"/reader",
			Some("rocks.delta.Reader"),
			"Read",
			&zbus::Fd::from(read),
		)
		.await
		.expect("read");
	assert_eq!(
		answer.body().deserialize::<String>().expect("text"),
		"through"
	);
	let large = "x".repeat(3 << 20);
	client
		.call_method(
			Some("org.freedesktop.DBus"),
			"/org/freedesktop/DBus",
			Some("org.freedesktop.DBus"),
			"NameHasOwner",
			&large,
		)
		.await
		.expect("answered");

	let details = HashMap::from([("polkit.subject-pid", relay.to_string())]);
	let refused = machine.begin_for(&registration, details).await;
	assert_eq!(
		error_name(refused),
		"org.freedesktop.PolicyKit1.Error.Cancelled"
	);
	let prompt = prompts.recv().await.expect("a prompt");
	assert_eq!(prompt.source[0].0, "one");
	let subject = prompt
		.details
		.iter()
		.find(|detail| detail.label == "Subject")
		.expect("a subject");
	let own = std::env::args().next().expect("a name");
	assert!(subject.value.contains(&own), "{subject:?}");

	drop(client);
	let gone = timeout(STEP, machine.unregistered.recv()).await;
	assert_eq!(gone.expect("in time"), Some(relay));
	bus.stop("one".to_owned()).await.expect("stopped");
	let ended = timeout(STEP, async {
		while machine.runtime.processes() != [machine.bus.id().expect("running")] {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	});
	ended.await.expect("only the test's bus is left");
}

async fn elevate(
	agent: &Agent,
	log: &std::path::Path,
) -> Result<String, elevation::service::Error> {
	elevation::service::Client::<BifConfig>::new(agent.rpc.remote(agent.address.clone()))
		.start(
			"test-one.service".to_owned(),
			"/socket".into(),
			"key of the client".to_owned(),
			log.to_str().expect("utf8").into(),
		)
		.await
}

async fn systemd(machine: &Machine, systemd: Systemd) {
	let server = machine.connection.object_server();
	server
		.at("/org/freedesktop/systemd1", systemd)
		.await
		.expect("served");
	machine
		.connection
		.request_name("org.freedesktop.systemd1")
		.await
		.expect("named");
}

#[tokio::test]
async fn elevating_asks_the_agent_that_elevates() {
	for role in [&["--local"][..], &[], &["--login-session"]] {
		let mut machine = Machine::start(None).await;
		let (tx, mut started) = mpsc::unbounded_channel();
		let served = Systemd {
			version: "262.2",
			started: Some(tx),
		};
		systemd(&machine, served).await;
		let agent = machine.agent(role).await;
		let log = machine.runtime.path().join("log");
		let says = async {
			let mut started = started.recv().await.expect("started");
			assert!(started.interactive);
			assert_eq!(started.unit, "test-one.service");
			let registration = machine.registration().await;
			assert_only_itself(&registration, &agent);
			assert_eq!(registration.sender, started.sender);
			let out = started
				.properties
				.remove("StandardOutputFileDescriptor")
				.expect("an output");
			let Variant::Fd(out) = &*out else {
				panic!("{out:?}");
			};
			let out = std::os::fd::AsFd::as_fd(out).try_clone_to_owned();
			let mut out = std::fs::File::from(out.expect("a descriptor"));
			std::io::Write::write_all(&mut out, b"key of the agent\n").expect("written");
			out
		};
		let (key, out) = timeout(STEP, async { tokio::join!(elevate(&agent, &log), says) })
			.await
			.expect("in time");
		assert_eq!(key.expect("a key"), "key of the agent");

		let client =
			elevation::service::Client::<BifConfig>::new(agent.rpc.remote(agent.address.clone()));
		let mut wait = std::pin::pin!(client.wait("test-one.service".to_owned()));
		let early = timeout(Duration::from_millis(200), &mut wait).await;
		assert!(early.is_err());
		drop(out);
		timeout(STEP, wait).await.expect("in time").expect("ended");
	}
}

#[tokio::test]
async fn only_what_cannot_elevate_is_unavailable() {
	use elevation::service::Error;
	let machine = Machine::start(None).await;
	let agent = machine.agent(&["--local"]).await;
	let log = machine.runtime.path().join("log");
	let missing = elevate(&agent, &log).await;
	assert!(matches!(missing, Err(Error::Unavailable(_))), "{missing:?}");

	for (version, unavailable) in [("255.4", true), ("262.2", false)] {
		let machine = Machine::start(None).await;
		let started = None;
		systemd(&machine, Systemd { version, started }).await;
		let agent = machine.agent(&["--local"]).await;
		match elevate(&agent, &log).await {
			Err(Error::Unavailable(_)) => assert!(unavailable),
			Err(Error::ElevateFailed(_)) => assert!(!unavailable),
			other => panic!("{other:?}"),
		}
	}
}

async fn bus_of_a_process(agent: &Agent, runtime: &Runtime) -> (String, String) {
	let linked = LinkedClient::<BifConfig>::new(agent.rpc.remote(agent.address.clone()));
	let found = runtime.path().join("found");
	let script = r#"printf '%s\n' "$DBUS_SYSTEM_BUS_ADDRESS" "$(command -v pkexec)" > "$1""#;
	let process = linked
		.spawn(SpawnSpec {
			program: "sh".to_owned(),
			args: vec![
				"-c".to_owned(),
				script.to_owned(),
				"sh".to_owned(),
				found.display().to_string(),
			],
			env: vec![],
			env_clear: false,
			cwd: None,
			stdin: StdioSpec::Null,
			stdout: StdioSpec::Null,
			stderr: StderrSpec::Null,
		})
		.await
		.expect("spawned");
	timeout(STEP, process.wait())
		.await
		.expect("in time")
		.expect("ended");
	let found = std::fs::read_to_string(found).expect("written");
	let (address, pkexec) = found.split_once('\n').expect("two lines");
	(address.to_owned(), pkexec.trim().to_owned())
}

async fn bus_of_a_shell(agent: &Agent, env: Vec<EnvVar>) -> (String, String) {
	let remote = agent.rpc.remote(agent.address.clone());
	let (pipe, accept) = remote.pipe("shell").await.expect("offered");
	let spec = ShellSpec {
		program: Some("sh".to_owned()),
		args: vec![
			"-c".to_owned(),
			"echo $DBUS_SYSTEM_BUS_ADDRESS; command -v pkexec".to_owned(),
		],
		env,
		env_clear: false,
		cwd: None,
		term: "dumb".to_owned(),
		cols: 200,
		rows: 24,
	};
	let _shell = PtyClient::<BifConfig>::new(remote)
		.open_shell_with(pipe, spec)
		.await
		.expect("a shell");
	let mut stream = accept.accept().await.expect("a stream");
	let mut said = String::new();
	timeout(STEP, stream.read_to_string(&mut said))
		.await
		.expect("in time")
		.expect("read");
	let (address, pkexec) = said.split_once("\r\n").expect("two lines");
	(address.to_owned(), pkexec.trim().to_owned())
}

#[tokio::test]
async fn a_bus_that_comes_up_late_is_used_from_then_on() {
	let runtime = Runtime::new();
	let address = format!("unix:path={}", runtime.path().join("system").display());
	let agent = agent_of(&address, &["--local"], &runtime).await;
	let (bus, pkexec) = bus_of_a_process(&agent, &runtime).await;
	assert_eq!(bus, address);
	let own = runtime.path().join("remowt-bus").display().to_string();
	assert!(!pkexec.starts_with(&own), "{pkexec}");

	let mut machine = Machine::start_in(runtime, None).await;
	let (bus, pkexec) = bus_of_a_process(&agent, &machine.runtime).await;
	assert_ne!(bus, address);
	assert!(pkexec.starts_with(&own), "{pkexec}");
	assert_eq!(bus_of_a_shell(&agent, vec![]).await, (bus.clone(), pkexec));

	let client = connect(&bus).await;
	let registration = machine.registration().await;
	assert_eq!(seen_as(&machine, &client).await, process_of(&registration));
}

#[tokio::test]
async fn what_an_agent_starts_is_answered_for_by_the_agent() {
	let mut machine = Machine::start(None).await;
	let mut agent = machine.agent(&["--local"]).await;
	let (tx, mut prompts) = mpsc::unbounded_channel();
	serve_prompts(&agent.rpc, Tells(tx));
	let (address, pkexec) = bus_of_a_process(&agent, &machine.runtime).await;
	let address = address.as_str();
	assert_ne!(address, machine.address);
	assert!(pkexec.contains("remowt-bus"), "{pkexec}");

	let client = connect(address).await;
	let registration = machine.registration().await;
	let relay = process_of(&registration);
	assert_eq!(seen_as(&machine, &client).await, relay);
	let details = HashMap::from([("polkit.subject-pid", relay.to_string())]);
	let refused = machine.begin_for(&registration, details).await;
	assert_eq!(
		error_name(refused),
		"org.freedesktop.PolicyKit1.Error.Cancelled"
	);
	let prompt = prompts.recv().await.expect("a prompt");
	assert_eq!(prompt.source[0].0, "polkit agent");

	agent.process.kill().await.expect("killed");
	let ended = timeout(STEP, async {
		while machine.runtime.processes() != [machine.bus.id().expect("running")] {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	});
	ended.await.expect("only the test's bus is left");
}

#[tokio::test]
async fn a_shell_gets_the_bus_unless_it_is_given_another() {
	let machine = Machine::start(None).await;
	let agent = machine.agent(&["--local"]).await;
	let given = EnvVar {
		key: "DBUS_SYSTEM_BUS_ADDRESS".to_owned(),
		value: "given".to_owned(),
	};
	for env in [vec![], vec![given]] {
		let is_given = !env.is_empty();
		let (address, pkexec) = bus_of_a_shell(&agent, env).await;
		assert_eq!(address == "given", is_given, "{address} {pkexec}");
		assert_ne!(address, machine.address);
		assert!(pkexec.contains("remowt-bus"), "{address} {pkexec}");
	}
}

#[tokio::test]
async fn a_session_outlives_its_agent() {
	let mut machine = Machine::start(None).await;
	let mut agent = machine.agent(&["--local"]).await;
	let bus = system_bus(&agent);
	let session = bus.ensure("one".to_owned()).await.expect("a session");
	let client = connect(&bus_of(&session)).await;
	let first = process(&machine.registration().await.subject);
	agent.process.kill().await.expect("killed");

	let unanswered = connect(&bus_of(&session)).await;
	let second = seen_as(&machine, &unanswered).await;
	assert_eq!(seen_as(&machine, &client).await, first);

	let next = machine.agent(&["--local"]).await;
	let bus = system_bus(&next);
	let found = bus.ensure("one".to_owned()).await.expect("a session");
	assert_eq!(found, session);
	let mut known = [
		process(&machine.registration().await.subject),
		process(&machine.registration().await.subject),
	];
	known.sort_unstable();
	let mut expected = [first, second];
	expected.sort_unstable();
	assert_eq!(known, expected);

	bus.stop("one".to_owned()).await.expect("stopped");
	bus.stop("one".to_owned()).await.expect("nothing to stop");
	let fresh = bus.ensure("one".to_owned()).await.expect("a session");
	assert_eq!(bus_of(&fresh), bus_of(&session));
	drop(connect(&bus_of(&fresh)).await);
	bus.stop("one".to_owned()).await.expect("stopped");
}

#[tokio::test]
async fn pkexec_runs_run0() {
	let machine = Machine::start(None).await;
	let agent = machine.agent(&["--local"]).await;
	let bus = system_bus(&agent);
	let session = bus.ensure("one".to_owned()).await.expect("a session");
	let tools = tempfile::tempdir().expect("tempdir");
	let run0 = tools.path().join("run0");
	std::fs::write(&run0, "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 7\n").expect("written");
	let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
	std::fs::set_permissions(&run0, mode).expect("mode");
	let run = |args: &[&str]| {
		let output = std::process::Command::new(session.programs.join("pkexec"))
			.args(args)
			.env("PATH", tools.path())
			.current_dir(tools.path())
			.output()
			.expect("run");
		let said = String::from_utf8(output.stdout).expect("utf8");
		(output.status.code(), said)
	};
	let here = tools.path().canonicalize().expect("a path");
	let expected = format!(
		"--user=root\n--chdir\n{}\n--background=\n--setenv=PKEXEC_UID={}\n--\n{}\n-x\n",
		here.display(),
		nix::unistd::getuid(),
		run0.display(),
	);
	assert_eq!(run(&["--keep-cwd", "run0", "-x"]), (Some(7), expected));
	assert_eq!(run(&["no-such-program"]).0, Some(127));
	assert_eq!(run(&["--user", "no-such-user", "run0"]).0, Some(127));
	bus.stop("one".to_owned()).await.expect("stopped");
}

#[tokio::test]
async fn answering_polkit_does_not_keep_the_processes_of_a_closed_link() {
	let machine = Machine::start(None).await;
	let mut agent = machine.agent(&[]).await;
	let bus = system_bus(&agent);
	bus.ensure("one".to_owned()).await.expect("a session");
	let linked = LinkedClient::<BifConfig>::new(agent.rpc.remote(agent.address.clone()));
	let marker = machine.runtime.path().join("child");
	let _process = linked
		.spawn(SpawnSpec {
			program: "sh".to_owned(),
			args: vec![
				"-c".to_owned(),
				"sleep 600 & wait".to_owned(),
				marker.display().to_string(),
			],
			env: vec![],
			env_clear: false,
			cwd: None,
			stdin: StdioSpec::Null,
			stdout: StdioSpec::Null,
			stderr: StderrSpec::Null,
		})
		.await
		.expect("spawned");
	let child = || {
		machine.runtime.processes().into_iter().any(|pid| {
			std::fs::read(format!("/proc/{pid}/cmdline"))
				.is_ok_and(|line| String::from_utf8_lossy(&line).contains("sleep 600"))
		})
	};
	assert!(child());
	agent.rpc.remove_direct(agent.address.clone());
	timeout(STEP, agent.process.wait())
		.await
		.expect("the agent exits")
		.expect("status");
	let ended = timeout(STEP, async {
		while child() {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	});
	ended.await.expect("the child ended");
}

struct Holds {
	opened: mpsc::UnboundedSender<Option<String>>,
	closed: mpsc::UnboundedSender<Option<String>>,
}

struct Open(mpsc::UnboundedSender<Option<String>>, Option<String>);
impl Drop for Open {
	fn drop(&mut self) {
		let _ = self.0.send(self.1.take());
	}
}

impl Prompter for Holds {
	async fn prompt_enum(&self, prompt: &Prompt, _: &[&str]) -> PromptResult<u32> {
		let _open = Open(self.closed.clone(), prompt.request.clone());
		let _ = self.opened.send(prompt.request.clone());
		std::future::pending().await
	}

	async fn prompt_text(&self, _: &Prompt, _: bool) -> PromptResult<String> {
		unreachable!("no identity was chosen")
	}

	async fn display_text(&self, _: &Prompt, _: bool) -> PromptResult<()> {
		Ok(())
	}
}

#[tokio::test]
async fn a_cancelled_request_closes_the_prompt_with_its_id() {
	let mut machine = Machine::start(None).await;
	let agent = machine.agent(&[]).await;
	let (opened, mut opens) = mpsc::unbounded_channel();
	let (closed, mut closes) = mpsc::unbounded_channel();
	serve_prompts(&agent.rpc, Holds { opened, closed });
	let registration = machine.registration().await;
	let cancel = async {
		let request = opens.recv().await.expect("a prompt");
		assert!(request.is_some());
		machine
			.connection
			.call_method(
				Some(registration.sender.as_str()),
				registration.path.as_str(),
				Some("org.freedesktop.PolicyKit1.AuthenticationAgent"),
				"CancelAuthentication",
				&"cookie",
			)
			.await
			.expect("cancelled");
		let closed = timeout(STEP, closes.recv()).await.expect("in time");
		assert_eq!(closed.expect("closed"), request);
	};
	let (result, ()) = tokio::join!(machine.begin(&registration), cancel);
	assert_eq!(
		error_name(result),
		"org.freedesktop.PolicyKit1.Error.Cancelled"
	);
}
