use std::fs::File;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use nix::sys::prctl::set_pdeathsig;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, dup2_stderr, getpgrp, getppid, getuid, setsid};
use remowt_link_shared::gateway;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{sleep, timeout};
use tracing::{debug, warn};
use zbus::{Connection, OwnedObjectPath, Variant};

use super::place::{Mode, Place, Running, Spec};

const STEP: Duration = Duration::from_secs(10);
const LOG_TAIL: usize = 5;
pub const OF_THE_AGENT: [&str; 6] = [
	"SUDO_ASKPASS",
	"SSH_ASKPASS",
	"SSH_ASKPASS_REQUIRE",
	"EDITOR",
	"VISUAL",
	gateway::SOCKET_ENV,
];
const NOT_PASSED: [&str; 8] = [
	"DISPLAY",
	"WAYLAND_DISPLAY",
	"WAYLAND_SOCKET",
	"XAUTHORITY",
	"XDG_CURRENT_DESKTOP",
	"XDG_SESSION_DESKTOP",
	"XDG_SESSION_ID",
	"DESKTOP_SESSION",
];
const BUS_CONFIG: &str = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>@address@</listen>
  <auth>EXTERNAL</auth>
  <standard_session_servicedirs/>
  <servicedir>/run/current-system/sw/share/dbus-1/services</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
  <limit name="max_incoming_bytes">1000000000</limit>
  <limit name="max_incoming_unix_fds">250000000</limit>
  <limit name="max_outgoing_bytes">1000000000</limit>
  <limit name="max_outgoing_unix_fds">250000000</limit>
  <limit name="max_message_size">1000000000</limit>
  <limit name="service_start_timeout">120000</limit>
  <limit name="auth_timeout">240000</limit>
  <limit name="pending_fd_timeout">150000</limit>
  <limit name="max_completed_connections">100000</limit>
  <limit name="max_incomplete_connections">10000</limit>
  <limit name="max_connections_per_user">100000</limit>
  <limit name="max_pending_service_starts">10000</limit>
  <limit name="max_names_per_connection">50000</limit>
  <limit name="max_match_rules_per_connection">50000</limit>
  <limit name="max_replies_per_connection">50000</limit>
</busconfig>
"#;
const SYSTEM_PATHS: [&str; 3] = ["/run/current-system/sw/bin", "/usr/bin", "/bin"];

#[derive(Serialize, Deserialize)]
pub enum Report<T = Running> {
	Ready(Box<T>),
	Taken,
	Failed(String),
}

struct Session {
	compositor: Child,
	bus: Child,
	running: Running,
}

pub async fn supervise(base: PathBuf) -> anyhow::Result<()> {
	if let Err(e) = hold(base).await {
		report(&Report::<Running>::Failed(format!("{e:#}")));
		return Err(e);
	}
	Ok(())
}

pub fn told<T: DeserializeOwned>() -> anyhow::Result<T> {
	Ok(serde_json::from_reader(io::stdin())?)
}

async fn hold(base: PathBuf) -> anyhow::Result<()> {
	setsid().context("leaving the agent's session")?;
	let spec: Spec = told()?;
	let place = Place::new(base, &spec.name).map_err(|e| anyhow!(e))?;
	let Some(lock) = place.take().context("locking the session")? else {
		report(&Report::<Running>::Taken);
		return Ok(());
	};
	let mut stop = signal(SignalKind::terminate())?;
	place.fresh_dir()?;
	dup2_stderr(File::create(place.log())?)?;
	let unit = own_scope("compositor", &spec.name).await;

	let started = tokio::select! {
		started = start(&place, spec, unit.clone()) => started,
		_ = stop.recv() => Err(anyhow!("it was stopped")),
	};
	let result = match started {
		Ok(mut session) => {
			place.announce(&session.running)?;
			report(&Report::Ready(Box::new(session.running)));
			tokio::select! {
				_ = stop.recv() => debug!("stopping"),
				status = session.compositor.wait() => warn!("the compositor ended: {status:?}"),
				status = session.bus.wait() => warn!("the bus ended: {status:?}"),
			}
			place.withdraw();
			let _ = session.compositor.kill().await;
			let _ = session.bus.kill().await;
			Ok(())
		}
		Err(e) => Err(e),
	};
	end_leftovers(unit.as_deref()).await;
	place.clear()?;
	place.release(lock)?;
	result
}

pub fn report(report: &Report<impl Serialize>) {
	let line = serde_json::to_string(report).expect("a report is plain data");
	let mut out = io::stdout();
	let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

async fn start(place: &Place, spec: Spec, unit: Option<String>) -> anyhow::Result<Session> {
	let keyboard = &spec.keyboard;
	let layout = [
		("XKB_DEFAULT_RULES", &keyboard.rules),
		("XKB_DEFAULT_MODEL", &keyboard.model),
		("XKB_DEFAULT_LAYOUT", &keyboard.layout),
		("XKB_DEFAULT_VARIANT", &keyboard.variant),
		("XKB_DEFAULT_OPTIONS", &keyboard.options),
	];
	let mut command = child(Path::new("/proc/self/exe"));
	command
		.arg0("remowt-agent")
		.args(["compositor", "--gpu", &spec.gpu, "--size"])
		.arg(format!("{}x{}", spec.width, spec.height))
		.arg(match spec.mode {
			Mode::Vnc => "--vnc",
			Mode::Windows => "--windows",
		})
		.arg(place.viewers(spec.mode))
		.env("XDG_RUNTIME_DIR", place.dir());
	for (key, value) in layout {
		match value {
			Some(value) => command.env(key, value),
			None => command.env_remove(key),
		};
	}
	let (compositor, display) = first_line(command, place, "the compositor").await?;

	let mut running = Running {
		pid: std::process::id() as i32,
		display: place.dir().join(display),
		bus: format!("unix:path={}", escaped(&place.bus())),
		spec,
		unit,
	};
	let config = place.dir().join("bus.conf");
	std::fs::write(&config, BUS_CONFIG.replace("@address@", &running.bus))?;
	let mut command = child(&dbus_daemon()?);
	command
		.args(["--nofork", "--nopidfile", "--print-address=1"])
		.arg("--config-file")
		.arg(config)
		.envs(running.env());
	let (bus, address) = first_line(command, place, "dbus-daemon").await?;
	running.bus = address;
	let accepted = timeout(STEP, connection(&running.bus))
		.await
		.map_err(anyhow::Error::from)
		.flatten()
		.with_context(|| {
			format!(
				"the bus refuses uid {}, is it in the machine's password database",
				getuid()
			)
		})?;
	drop(accepted);
	Ok(Session {
		compositor,
		bus,
		running,
	})
}

pub fn child(program: &Path) -> Command {
	let mut command = Command::new(program);
	command
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit())
		.kill_on_drop(true);
	for key in NOT_PASSED {
		command.env_remove(key);
	}
	let supervisor = Pid::this();
	unsafe {
		command.pre_exec(move || {
			set_pdeathsig(Signal::SIGKILL)?;
			if getppid() != supervisor {
				return Err(io::Error::other("the supervisor is gone"));
			}
			Ok(())
		});
	}
	command
}

async fn first_line(
	mut command: Command,
	place: &Place,
	what: &str,
) -> anyhow::Result<(Child, String)> {
	let mut child = command
		.spawn()
		.with_context(|| format!("starting {what}"))?;
	let mut line = String::new();
	let mut out = BufReader::new(child.stdout.take().expect("piped"));
	timeout(STEP, out.read_line(&mut line))
		.await
		.map_err(|_| anyhow!("{what} is not ready after {STEP:?}"))??;
	match line.strip_suffix('\n') {
		Some(line) => Ok((child, line.to_owned())),
		None => bail!("{what} ended: {}", log_tail(&place.log())),
	}
}

fn log_tail(log: &Path) -> String {
	let log = std::fs::read(log).unwrap_or_default();
	let log = String::from_utf8_lossy(&log);
	let lines: Vec<&str> = log.lines().collect();
	lines[lines.len().saturating_sub(LOG_TAIL)..].join("; ")
}

fn dbus_daemon() -> anyhow::Result<PathBuf> {
	let path = std::env::var_os("PATH").unwrap_or_default();
	std::env::split_paths(&path)
		.chain(SYSTEM_PATHS.map(PathBuf::from))
		.map(|dir| dir.join("dbus-daemon"))
		.find(|program| program.is_file())
		.context("dbus-daemon is not installed")
}

pub fn escaped(path: &Path) -> String {
	path.as_os_str()
		.as_bytes()
		.iter()
		.map(|byte| match byte {
			b'-' | b'_' | b'/' | b'.' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
				char::from(*byte).to_string()
			}
			other => format!("%{other:02x}"),
		})
		.collect()
}

async fn connection(address: &str) -> anyhow::Result<Connection> {
	let bus = zbus::connection::Builder::address(address).build().await?;
	Ok(bus)
}

async fn user_systemd(
	method: &str,
	body: &(impl Serialize + zbus::DynamicType),
) -> anyhow::Result<()> {
	let address = format!("unix:path=/run/user/{}/bus", getuid());
	let call = async {
		let bus = connection(&address).await?;
		let answer = bus
			.call_method(
				Some("org.freedesktop.systemd1"),
				"/org/freedesktop/systemd1",
				Some("org.freedesktop.systemd1.Manager"),
				method,
				body,
			)
			.await?;
		answer.body().deserialize::<OwnedObjectPath>()?;
		anyhow::Ok(())
	};
	timeout(STEP, call).await?
}

pub async fn own_scope(kind: &str, name: &str) -> Option<String> {
	if !Path::new("/run/systemd/system").is_dir() {
		return None;
	}
	let pid = std::process::id();
	let unit = format!("remowt-{kind}-{name}-{pid}.scope");
	match enter_scope(kind, &unit, pid).await {
		Ok(()) => Some(unit),
		Err(e) => {
			warn!("no scope of its own, the session ends with the agent's unit: {e:#}");
			None
		}
	}
}

async fn enter_scope(kind: &str, unit: &str, pid: u32) -> anyhow::Result<()> {
	let properties = vec![
		("PIDs", Variant::from(vec![pid])),
		(
			"Description",
			Variant::from(format!("remowt {kind} session")),
		),
		("CollectMode", Variant::from("inactive-or-failed")),
	];
	let others: Vec<(&str, Vec<(&str, Variant<'_>)>)> = Vec::new();
	user_systemd("StartTransientUnit", &(unit, "fail", properties, others)).await?;
	timeout(STEP, async {
		loop {
			if std::fs::read_to_string("/proc/self/cgroup")?.contains(unit) {
				return anyhow::Ok(());
			}
			sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.context("waiting for the scope")?
}

pub async fn end_leftovers(unit: Option<&str>) {
	let _ = killpg(getpgrp(), Signal::SIGTERM);
	if let Some(unit) = unit
		&& let Err(e) = user_systemd("StopUnit", &(unit, "replace")).await
	{
		warn!("stopping {unit} failed: {e:#}");
	}
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::escaped;

	#[test]
	fn a_bus_address_keeps_only_plain_characters() {
		assert_eq!(escaped(Path::new("/run/a-b_1.d/bus")), "/run/a-b_1.d/bus");
		assert_eq!(escaped(Path::new("/a b,c=%")), "/a%20b%2cc%3d%25");
	}
}
