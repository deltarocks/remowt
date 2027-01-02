use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::{Pid, getpgrp, getuid};
use remowt_link_shared::gateway;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command;
use tokio::time::{Instant, sleep, timeout};
use tracing::warn;
use zbus::{Connection, OwnedObjectPath, Variant};

pub mod place;

use place::Place;

pub const START: Duration = Duration::from_secs(45);
const STOP: Duration = Duration::from_secs(20);
pub const POLL: Duration = Duration::from_millis(20);
const STEP: Duration = Duration::from_secs(10);
pub const OF_THE_AGENT: [&str; 6] = [
	"SUDO_ASKPASS",
	"SSH_ASKPASS",
	"SSH_ASKPASS_REQUIRE",
	"EDITOR",
	"VISUAL",
	gateway::SOCKET_ENV,
];
#[derive(Serialize, Deserialize)]
pub enum Report<T> {
	Ready(Box<T>),
	Taken,
	Failed(String),
}

pub async fn start<T: DeserializeOwned>(
	supervisor: &str,
	base: PathBuf,
	spec: &impl Serialize,
) -> anyhow::Result<Report<T>> {
	let spec = serde_json::to_string(spec)?;
	let command = supervisor;
	let mut process = Command::new("/proc/self/exe");
	for key in OF_THE_AGENT {
		process.env_remove(key);
	}
	let mut supervisor = process
		.arg0("remowt-agent")
		.arg(command)
		.arg(base)
		.current_dir("/")
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()?;
	let pid = supervisor.id();
	let mut told = supervisor.stdin.take().expect("piped");
	told.write_all(spec.as_bytes()).await?;
	drop(told);
	let mut out = BufReader::new(supervisor.stdout.take().expect("piped"));
	tokio::spawn(async move { supervisor.wait().await });
	let mut line = String::new();
	match timeout(START, out.read_line(&mut line)).await {
		Ok(read) => read?,
		Err(_) => {
			if let Some(pid) = pid {
				let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
			}
			bail!("it is not ready after {START:?}");
		}
	};
	if line.is_empty() {
		bail!("its supervisor ended without a word");
	}
	Ok(serde_json::from_str(&line)?)
}

pub async fn end(place: &Place) -> anyhow::Result<()> {
	let Some(holder) = place.holder()? else {
		return Ok(());
	};
	ensure!(holder.as_raw() > 0, "it runs in another pid namespace");
	for signal in [Signal::SIGTERM, Signal::SIGKILL] {
		let _ = kill(holder, signal);
		let deadline = Instant::now() + STOP;
		while Instant::now() < deadline {
			if place.holder()? != Some(holder) {
				return Ok(());
			}
			sleep(POLL).await;
		}
	}
	bail!("process {holder} does not end")
}

pub fn told<T: DeserializeOwned>() -> anyhow::Result<T> {
	Ok(serde_json::from_reader(io::stdin())?)
}

pub fn report(report: &Report<impl Serialize>) {
	let line = serde_json::to_string(report).expect("a report is plain data");
	let mut out = io::stdout();
	let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

pub async fn connection(address: &str) -> anyhow::Result<Connection> {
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
