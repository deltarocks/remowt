use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWriteExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

use crate::share::{Secret, ShareState};
use crate::share_layout::{Backing, LayoutStore, ShareLayout};
use crate::share_watch::{ShareWatch, ShareWatcher, os_watcher};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, info, warn};

pub(crate) const RESTART: Duration = Duration::from_secs(10);
pub(crate) const MAP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const LOCKOUT: Duration = Duration::from_secs(62);
pub(crate) const REJECTED_RETRY: Duration = Duration::from_secs(65);
pub(crate) const FAILURE_CACHE: Duration = Duration::from_secs(30);
pub(crate) const APPLY_LIMIT: Duration = Duration::from_secs(90);
const REMAP_WRITE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
	pub restart: Duration,
	pub map_timeout: Duration,
	pub lockout: Duration,
	pub settle: Duration,
	pub rejected_retry: Duration,
	pub failure_cache: Duration,
	pub apply_limit: Duration,
}

pub(crate) const TIMING: Timing = Timing {
	restart: RESTART,
	map_timeout: MAP_TIMEOUT,
	lockout: LOCKOUT,
	settle: RESTART,
	rejected_retry: REJECTED_RETRY,
	failure_cache: FAILURE_CACHE,
	apply_limit: APPLY_LIMIT,
};
const SECRET_ENV: &str = "SBX_GUESTFS_SECRET";

#[derive(clap::Args, Clone, Debug, PartialEq)]
pub(crate) struct ServiceArgs {
	#[arg(
		long,
		required_unless_present = "pipe",
		conflicts_with = "pipe",
		help = "Serve the link on the virtio-serial port \\\\.\\Global\\<name>"
	)]
	pub serial: Option<String>,
	#[arg(long, help = "Serve the link on the named pipe \\\\.\\pipe\\<name>")]
	pub pipe: Option<String>,
	#[arg(long, help = "Append the service's log to this file")]
	pub log: Option<PathBuf>,
	#[arg(
		long,
		help = "sbx-guestfs.exe, kept running as `watch --apply` with the share layout: the one below, or without it the one the host sends with configure_share, kept for the next start"
	)]
	pub guestfs: Option<PathBuf>,
	#[arg(long, requires_all = ["guestfs", "layout_backing"])]
	pub layout_root: Option<PathBuf>,
	#[arg(long, requires_all = ["guestfs", "layout_root"])]
	pub layout_backing: Option<PathBuf>,
	#[arg(
		long,
		requires = "layout_root",
		help = "An owned directory; one name per flag"
	)]
	pub layout_owned: Vec<String>,
	#[arg(
		long,
		requires_all = ["layout_root", "share_name", "share_user"],
		help = "Map the SMB share of this server in the service's session before making the bind links, once the share's secret reaches the service"
	)]
	pub share_server: Option<String>,
	#[arg(long, requires = "share_server")]
	pub share_name: Option<String>,
	#[arg(long, requires = "share_server")]
	pub share_port: Option<u16>,
	#[arg(long, requires = "share_server")]
	pub share_user: Option<String>,
}

pub(crate) fn push(out: &mut Vec<OsString>, name: &str, value: impl AsRef<OsStr>) {
	let mut arg = OsString::from(format!("--{name}="));
	arg.push(value);
	out.push(arg);
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShareCommands {
	pub map: Vec<OsString>,
	pub unmap: Vec<OsString>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Layout {
	pub program: PathBuf,
	pub share: Option<ShareCommands>,
	pub watch: Vec<OsString>,
	pub remove: Vec<OsString>,
	pub backing: Option<PathBuf>,
}

impl ServiceArgs {
	pub(crate) fn to_args(&self) -> Vec<OsString> {
		let mut out = Vec::new();
		let mut flag = |name: &str, value: Option<&OsStr>| {
			if let Some(value) = value {
				push(&mut out, name, value);
			}
		};
		flag("serial", self.serial.as_deref().map(OsStr::new));
		flag("pipe", self.pipe.as_deref().map(OsStr::new));
		flag("log", self.log.as_deref().map(Path::as_os_str));
		flag("guestfs", self.guestfs.as_deref().map(Path::as_os_str));
		flag(
			"layout-root",
			self.layout_root.as_deref().map(Path::as_os_str),
		);
		flag(
			"layout-backing",
			self.layout_backing.as_deref().map(Path::as_os_str),
		);
		for owned in &self.layout_owned {
			flag("layout-owned", Some(OsStr::new(owned)));
		}
		flag("share-server", self.share_server.as_deref().map(OsStr::new));
		flag("share-name", self.share_name.as_deref().map(OsStr::new));
		let port = self.share_port.map(|p| p.to_string());
		flag("share-port", port.as_deref().map(OsStr::new));
		flag("share-user", self.share_user.as_deref().map(OsStr::new));
		out
	}

	pub(crate) fn layout(&self) -> Option<Layout> {
		let program = self.guestfs.clone()?;
		let root = self.layout_root.as_ref()?;
		let mut args: Vec<OsString> = Vec::new();
		push(&mut args, "root", root);
		if let Some(backing) = &self.layout_backing {
			push(&mut args, "backing", backing);
		}
		for owned in &self.layout_owned {
			push(&mut args, "owned", owned);
		}
		let watch = ["watch", "--apply"]
			.into_iter()
			.map(OsString::from)
			.chain(args.clone())
			.collect();
		let remove = std::iter::once(OsString::from("remove"))
			.chain(args)
			.collect();
		let share = self.share_server.as_ref().map(|server| {
			let mut args = Vec::new();
			push(&mut args, "server", server);
			if let Some(share) = &self.share_name {
				push(&mut args, "share", share);
			}
			if let Some(port) = self.share_port {
				push(&mut args, "port", port.to_string());
			}
			if let Some(user) = &self.share_user {
				push(&mut args, "user", user);
			}
			let command = |verb: &str| {
				[OsString::from(verb)]
					.into_iter()
					.chain(args.clone())
					.collect()
			};
			ShareCommands {
				map: command("map"),
				unmap: command("unmap"),
			}
		});
		Some(Layout {
			program,
			share,
			watch,
			remove,
			backing: self.layout_backing.clone(),
		})
	}

	pub(crate) fn share_layout(&self) -> Option<ShareLayout> {
		let backing = Backing {
			server: self.share_server.clone()?,
			port: self.share_port,
			share: self.share_name.clone()?,
			user: self.share_user.clone()?,
		};
		let layout = ShareLayout::checked(
			self.layout_root.as_ref()?.to_str()?,
			backing,
			self.layout_owned.clone(),
		)
		.ok()?;
		(self.layout_backing.as_deref()? == Path::new(&layout.unc())).then_some(layout)
	}
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub(crate) enum GuestfsEvent {
	Applied {
		api: String,
		#[serde(default)]
		kept: Option<bool>,
	},
	Changed {
		kind: String,
		paths: Vec<PathBuf>,
	},
	Remade {
		dir: PathBuf,
	},
	Error {
		message: String,
	},
	ApplyFailed {
		code: Option<i64>,
		message: String,
	},
	ShareLost {
		backing: PathBuf,
		code: Option<i64>,
		message: String,
		#[serde(default)]
		started_ms: Option<u64>,
	},
}

fn log_output(program: &Path, line: &str) {
	match serde_json::from_str::<GuestfsEvent>(line) {
		Ok(GuestfsEvent::Applied {
			api,
			kept: Some(true),
		}) => info!(api = %api, "sbx-guestfs kept the bind links in place"),
		Ok(GuestfsEvent::Applied { api, .. }) => {
			info!(api = %api, "sbx-guestfs made the bind links")
		}
		Ok(GuestfsEvent::ApplyFailed { code, message }) => warn!(
			?code,
			message = %message,
			"sbx-guestfs could not apply the layout"
		),
		Ok(GuestfsEvent::Changed { kind, paths }) => {
			debug!(kind = %kind, ?paths, "an owned directory changed")
		}
		Ok(GuestfsEvent::Remade { dir }) => warn!(
			dir = %dir.display(),
			"sbx-guestfs made an owned directory again; changes made meanwhile were not reported"
		),
		Ok(GuestfsEvent::Error { message }) => {
			warn!(message = %message, "sbx-guestfs reported an error")
		}
		Ok(GuestfsEvent::ShareLost {
			backing,
			code,
			message,
			started_ms,
		}) => warn!(
			backing = %backing.display(),
			?code,
			?started_ms,
			message = %message,
			"sbx-guestfs reports the share lost"
		),
		Err(_) => info!("{}: {line}", program.display()),
	}
}

async fn relay(stream: Option<impl AsyncRead + Unpin>, program: &Path, errors: bool) {
	let Some(stream) = stream else {
		return;
	};
	let mut lines = BufReader::new(stream).lines();
	while let Ok(Some(line)) = lines.next_line().await {
		if errors {
			warn!("{}: {line}", program.display());
		} else {
			log_output(program, &line);
		}
	}
}

#[cfg(windows)]
fn job_for(
	child: &tokio::process::Child,
	program: &Path,
) -> Option<remowt_endpoints::subprocess::job::Job> {
	let job = remowt_endpoints::subprocess::job::Job::new()
		.inspect_err(|e| warn!("no job object for {}: {e}", program.display()))
		.ok()?;
	if let Err(e) = job.assign(child) {
		warn!("{} runs outside the job object: {e}", program.display());
	}
	Some(job)
}

const CONNECTED_WITH_ANOTHER_PASSWORD: i64 = 1219;
const INVALID_PASSWORD: i64 = 86;
const LOGON_FAILURE: i64 = 1326;
const LOCKED_OUT: i64 = 1909;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
	Coded,
	Unstructured,
	Local,
}

#[derive(Debug, Clone, PartialEq)]
struct Failure {
	source: Source,
	code: Option<i64>,
	message: String,
}

impl Failure {
	fn local(message: String) -> Self {
		Self {
			source: Source::Local,
			code: None,
			message,
		}
	}
}

#[derive(Deserialize)]
struct FailedLine {
	code: Option<i64>,
	failed: String,
	message: String,
}

async fn finished(
	program: &Path,
	args: &[OsString],
	secret: Option<&str>,
	what: &str,
	bound: Duration,
) -> Result<String, Failure> {
	let mut command = Command::new(program);
	command
		.args(args)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	if let Some(secret) = secret {
		command.env(SECRET_ENV, secret);
	}
	let child = command
		.spawn()
		.map_err(|e| Failure::local(format!("starting {}: {e}", program.display())))?;
	#[cfg(windows)]
	let _job = job_for(&child, program);
	let output = timeout(bound, child.wait_with_output())
		.await
		.map_err(|_| {
			Failure::local(format!(
				"{what} did not finish within {bound:?} and was stopped"
			))
		})?
		.map_err(|e| Failure::local(format!("waiting for {}: {e}", program.display())))?;
	let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
	let stderr = String::from_utf8_lossy(&output.stderr);
	if !output.status.success() {
		let coded = stdout
			.lines()
			.find_map(|line| serde_json::from_str::<FailedLine>(line).ok());
		return Err(match coded {
			Some(line) => Failure {
				source: Source::Coded,
				code: line.code,
				message: format!(
					"sbx-guestfs {} failed ({}): {}",
					line.failed,
					line.code
						.map_or_else(|| "no code".to_owned(), |code| code.to_string()),
					line.message
				),
			},
			None => Failure {
				source: Source::Unstructured,
				code: None,
				message: format!(
					"sbx-guestfs older than 912fb3f7: {what} failed ({}) without its error line: {}",
					output.status,
					stderr.trim()
				),
			},
		});
	}
	for line in stderr.lines() {
		warn!("{}: {line}", program.display());
	}
	Ok(stdout)
}

async fn cancelled(program: &Path, share: &ShareCommands, bound: Duration) {
	match finished(program, &share.unmap, None, "sbx-guestfs unmap", bound).await {
		Ok(_) => info!("cancelled the share's connection"),
		Err(e) => warn!("cancelling the share's connection failed: {}", e.message),
	}
}

async fn mapped(
	program: &Path,
	share: &ShareCommands,
	secret: &str,
	bound: Duration,
) -> Result<String, Failure> {
	let map = || finished(program, &share.map, Some(secret), "sbx-guestfs map", bound);
	let stdout = match map().await {
		Err(e) if e.code == Some(CONNECTED_WITH_ANOTHER_PASSWORD) => {
			info!(
				"the share is connected with another password, cancelling that connection: {}",
				e.message
			);
			cancelled(program, share, bound).await;
			map().await?
		}
		outcome => outcome?,
	};
	Ok(stdout
		.lines()
		.find_map(|line| {
			let value: serde_json::Value = serde_json::from_str(line).ok()?;
			Some(value.get("mapped")?.as_str()?.to_owned())
		})
		.unwrap_or_else(|| stdout.trim().to_owned()))
}

enum WatchEvent {
	Applied,
	ApplyFailed {
		code: Option<i64>,
		message: String,
	},
	ShareLost {
		code: Option<i64>,
		started_ms: Option<u64>,
	},
	Ended {
		applied: bool,
	},
}

async fn watched(
	layout: &Layout,
	events: &mpsc::UnboundedSender<WatchEvent>,
	remaps: &mut watch::Receiver<String>,
) -> bool {
	let spawned = Command::new(&layout.program)
		.args(&layout.watch)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn();
	let mut child = match spawned {
		Ok(child) => child,
		Err(e) => {
			warn!("starting {} failed: {e}", layout.program.display());
			return false;
		}
	};
	#[cfg(windows)]
	let _job = job_for(&child, &layout.program);
	let mut stdin = child.stdin.take();
	let stdout = child.stdout.take().expect("piped");
	let mut lines = BufReader::new(stdout).lines();
	let stderr = relay(child.stderr.take(), &layout.program, true);
	tokio::pin!(stderr);
	let mut stderr_open = true;
	let mut applied = false;
	loop {
		tokio::select! {
			line = lines.next_line() => {
				let Ok(Some(line)) = line else {
					break;
				};
				log_output(&layout.program, &line);
				match serde_json::from_str::<GuestfsEvent>(&line) {
					Ok(GuestfsEvent::Applied { .. }) => {
						applied = true;
						let _ = events.send(WatchEvent::Applied);
					}
					Ok(GuestfsEvent::ApplyFailed { code, message }) => {
						let _ = events.send(WatchEvent::ApplyFailed { code, message });
					}
					Ok(GuestfsEvent::ShareLost { code, started_ms, .. }) => {
						let _ = events.send(WatchEvent::ShareLost { code, started_ms });
					}
					_ => {}
				}
			}
			() = &mut stderr, if stderr_open => stderr_open = false,
			Ok(()) = remaps.changed(), if stdin.is_some() => {
				let line = format!("{}\n", *remaps.borrow_and_update());
				let mut writer = stdin.take().expect("stdin is open");
				match timeout(REMAP_WRITE, writer.write_all(line.as_bytes())).await {
					Ok(Ok(())) => stdin = Some(writer),
					Ok(Err(e)) => warn!(
						"telling {} of the new mapping failed: {e}",
						layout.program.display()
					),
					Err(_) => warn!(
						"{} did not read the new mapping on stdin within {REMAP_WRITE:?}, so it is older than 827eaa0f; it is no longer told of new mappings and learns of them from its next share check",
						layout.program.display()
					),
				}
			}
		}
	}
	let status = child.wait().await;
	warn!("{} ended ({status:?})", layout.program.display());
	applied
}

async fn keep_watching(
	layout: Layout,
	events: mpsc::UnboundedSender<WatchEvent>,
	mut remaps: watch::Receiver<String>,
	restart: Duration,
) {
	loop {
		let applied = watched(&layout, &events, &mut remaps).await;
		if events.send(WatchEvent::Ended { applied }).is_err() {
			return;
		}
		sleep(restart).await;
	}
}

enum Credential {
	Rejected,
	LockedOut,
	Misconfigured,
	Other,
}

fn credential(code: Option<i64>) -> Credential {
	match code {
		Some(INVALID_PASSWORD | LOGON_FAILURE) => Credential::Rejected,
		Some(LOCKED_OUT) => Credential::LockedOut,
		_ => Credential::Other,
	}
}

fn classified(failure: &Failure) -> Credential {
	match failure.source {
		Source::Unstructured => Credential::Misconfigured,
		Source::Coded => credential(failure.code),
		Source::Local => Credential::Other,
	}
}

enum Done {
	Mapped(Secret, Result<String, Failure>),
	Cancelled,
}

type Operation = Pin<Box<dyn Future<Output = Done> + Send>>;

struct Keeper {
	share: Arc<ShareState>,
	timing: Timing,
	latest: Option<Secret>,
	rejected: HashMap<String, Instant>,
	refused: u64,
	resend: Option<u64>,
	stalled: Option<u64>,
	mapped: Option<(Secret, String)>,
	lost: bool,
	applied: bool,
	pending: bool,
	pending_deadline: Option<Instant>,
	cancel: bool,
	locked_until: Option<Instant>,
	last_try: Option<(String, Instant)>,
	settled: Option<Instant>,
	mapped_ms: Option<u64>,
}

fn now_ms() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |since| since.as_millis() as u64)
}

impl Keeper {
	fn new(share: Arc<ShareState>, timing: Timing) -> Self {
		Self {
			share,
			timing,
			latest: None,
			rejected: HashMap::new(),
			refused: 0,
			resend: None,
			stalled: None,
			mapped: None,
			lost: false,
			applied: false,
			pending: false,
			pending_deadline: None,
			cancel: false,
			locked_until: None,
			last_try: None,
			settled: None,
			mapped_ms: None,
		}
	}

	fn generation(&self, secret: &Secret) -> u64 {
		match &self.latest {
			Some(latest) if latest.value == secret.value => {
				latest.generation.max(secret.generation)
			}
			_ => secret.generation,
		}
	}

	fn wait_for_link(&mut self) {
		self.pending = true;
		if self.pending_deadline.is_none() {
			self.pending_deadline = Some(Instant::now() + self.timing.apply_limit);
		}
		self.answer();
	}

	fn answer(&mut self) {
		if !self.pending || !self.applied {
			return;
		}
		let Some((secret, root)) = self.mapped.clone() else {
			return;
		};
		self.share.mapped(self.generation(&secret), root);
		self.pending = false;
		self.pending_deadline = None;
	}

	fn deadline(&self) -> Option<Instant> {
		self.pending_deadline
			.filter(|_| self.pending && !self.applied)
	}

	fn overdue(&mut self) {
		self.pending_deadline = None;
		if let Some((secret, _)) = &self.mapped {
			self.share.failed(
				self.generation(secret),
				format!(
					"the bind link was not made within {:?} of the map",
					self.timing.apply_limit
				),
			);
		}
	}

	fn secret(&mut self, latest: Option<Secret>) {
		let request = latest.as_ref().is_some_and(|latest| {
			self.latest
				.as_ref()
				.is_none_or(|previous| previous.generation != latest.generation)
		});
		self.latest = latest;
		let Some(latest) = self.latest.clone() else {
			return;
		};
		if request
			&& let Some(rejected) = self.rejected.get(&latest.value)
			&& Instant::now() >= *rejected + self.timing.failure_cache
		{
			self.resend = Some(latest.generation);
		}
		if let Some((mapped, _)) = &self.mapped
			&& mapped.value == latest.value
			&& !self.lost
		{
			self.wait_for_link();
		}
	}

	fn replaces(&self, running: &str) -> bool {
		self.latest
			.as_ref()
			.is_some_and(|latest| latest.value != running)
	}

	fn next(&mut self) -> Option<Instant> {
		if self.cancel {
			return Some(Instant::now());
		}
		let latest = self.latest.clone()?;
		if self
			.stalled
			.is_some_and(|stalled| stalled >= latest.generation)
		{
			return None;
		}
		let mut at = Instant::now();
		if let Some(rejected) = self.rejected.get(&latest.value).copied() {
			if self.resend != Some(latest.generation) {
				if latest.generation > self.refused {
					self.refused = latest.generation;
					self.share.failed(
						latest.generation,
						format!(
							"the share rejected this password; it is tried again {:?} after the rejection, or at once when sent again from {:?} after it",
							self.timing.rejected_retry, self.timing.failure_cache
						),
					);
				}
				at = rejected + self.timing.rejected_retry;
			}
		} else if let Some((mapped, _)) = &self.mapped
			&& mapped.value == latest.value
			&& !self.lost
		{
			return None;
		} else if let Some((value, when)) = &self.last_try
			&& *value == latest.value
		{
			at = at.max(*when + self.timing.restart);
		}
		if let Some(until) = self.locked_until {
			at = at.max(until);
		}
		Some(at)
	}

	fn start(&mut self, program: &Path, commands: &ShareCommands) -> (Option<String>, Operation) {
		let program = program.to_owned();
		let commands = commands.clone();
		let bound = self.timing.map_timeout;
		if std::mem::take(&mut self.cancel) {
			return (
				None,
				Box::pin(async move {
					cancelled(&program, &commands, bound).await;
					Done::Cancelled
				}),
			);
		}
		self.resend = None;
		self.locked_until = None;
		let secret = self.latest.clone().expect("a secret to map");
		(
			Some(secret.value.clone()),
			Box::pin(async move {
				let outcome = mapped(&program, &commands, &secret.value, bound).await;
				Done::Mapped(secret, outcome)
			}),
		)
	}

	fn done(&mut self, done: Done) -> bool {
		let Done::Mapped(secret, outcome) = done else {
			return false;
		};
		let now = Instant::now();
		self.last_try = Some((secret.value.clone(), now));
		let generation = self.generation(&secret);
		match outcome {
			Ok(root) => {
				info!(root = %root, "mapped the share");
				self.rejected.remove(&secret.value);
				self.lost = false;
				self.cancel = false;
				self.settled = Some(now + self.timing.settle);
				self.mapped_ms = Some(now_ms());
				self.mapped = Some((secret, root));
				self.pending_deadline = None;
				self.wait_for_link();
				true
			}
			Err(failure) => {
				if self
					.mapped
					.as_ref()
					.is_some_and(|(mapped, _)| mapped.value != secret.value)
				{
					self.mapped = None;
					self.lost = false;
				}
				match classified(&failure) {
					Credential::Misconfigured => {
						warn!(
							"sbx-guestfs is older than 912fb3f7, so the service cannot tell why the map failed; it maps again only when the host sends a password: {}",
							failure.message
						);
						self.stalled = Some(generation);
					}
					Credential::Rejected => {
						warn!(
							"the share rejected the password, trying it again in {:?} unless the host sends another: {}",
							self.timing.rejected_retry, failure.message
						);
						self.rejected.insert(secret.value, now);
						self.refused = self.refused.max(generation);
						self.mapped = None;
						self.lost = false;
					}
					Credential::LockedOut => {
						self.locked_until = Some(now + self.timing.lockout);
						warn!(
							"the share locked the user out, trying the newest password in {:?}: {}",
							self.timing.lockout, failure.message
						);
					}
					Credential::Other => warn!(
						"mapping the share failed, trying again in {:?}: {}",
						self.timing.restart, failure.message
					),
				}
				self.share.failed(generation, failure.message);
				false
			}
		}
	}

	fn watched(&mut self, event: WatchEvent, busy: bool) {
		match event {
			WatchEvent::Applied => {
				self.applied = true;
				self.answer();
			}
			WatchEvent::ApplyFailed { code, message } => {
				let settling = self.settled.is_some_and(|settled| Instant::now() < settled);
				if self.pending
					&& !settling && let Some((secret, _)) = &self.mapped
				{
					self.share.failed(
						self.generation(secret),
						format!(
							"the bind link could not be made ({}): {message}",
							code.map_or_else(|| "no code".to_owned(), |code| code.to_string())
						),
					);
				}
			}
			WatchEvent::Ended { applied } => {
				self.applied = false;
				if self.pending
					&& let Some((secret, _)) = &self.mapped
				{
					self.share.failed(
						self.generation(secret),
						"watch ended before it made the bind link".to_owned(),
					);
				}
				if !applied && self.mapped.is_some() {
					self.lost = true;
				}
			}
			WatchEvent::ShareLost { code, started_ms } => {
				let stale = match started_ms {
					Some(started) => self.mapped_ms.is_some_and(|mapped| started < mapped),
					None => self.settled.is_some_and(|settled| Instant::now() < settled),
				};
				if busy || stale {
					info!(
						?code,
						?started_ms,
						"share-lost from a check that started before the last map, or while mapping, left to the next check"
					);
					return;
				}
				let Some((secret, _)) = self.mapped.clone() else {
					return;
				};
				self.share.lost();
				match credential(code) {
					Credential::Rejected => {
						warn!(
							"the share rejects the password, cancelling the connection; trying the password again in {:?} unless the host sends another",
							self.timing.rejected_retry
						);
						self.rejected.insert(secret.value, Instant::now());
						self.dropped();
					}
					Credential::LockedOut => {
						warn!(
							"the share locked the user out, cancelling the connection and trying the newest password in {:?}",
							self.timing.lockout
						);
						if self.locked_until.is_none() {
							self.locked_until = Some(Instant::now() + self.timing.lockout);
						}
						self.dropped();
					}
					Credential::Misconfigured | Credential::Other => {
						if !self.lost {
							info!("the share is lost, mapping it again with the same password");
						}
						self.lost = true;
					}
				}
			}
		}
	}

	fn dropped(&mut self) {
		self.mapped = None;
		self.lost = false;
		self.pending = false;
		self.pending_deadline = None;
		self.cancel = true;
	}
}

pub(crate) async fn keep_layout(layout: Layout, share: Arc<ShareState>, timing: Timing) {
	keep_layout_watching(layout, share, timing, os_watcher()).await;
}

pub(crate) async fn keep_layout_watching(
	layout: Layout,
	share: Arc<ShareState>,
	timing: Timing,
	watcher: ShareWatcher,
) {
	keep_layout_while(layout, share, timing, watcher, Kept::default()).await;
}

#[derive(Default)]
struct Kept {
	layout: Option<Arc<ShareLayout>>,
	early: bool,
	stop: Option<watch::Receiver<bool>>,
}

impl Kept {
	fn foreign(&self, latest: Option<&Secret>) -> bool {
		self.layout.as_ref().is_some_and(|mine| {
			latest
				.and_then(|secret| secret.layout.as_ref())
				.is_some_and(|wanted| **wanted != **mine)
		})
	}
}

async fn keep_layout_while(
	layout: Layout,
	share: Arc<ShareState>,
	timing: Timing,
	watcher: ShareWatcher,
	mut kept: Kept,
) {
	let Some(commands) = layout.share.clone() else {
		return supervise(layout.program, layout.watch, timing.restart).await;
	};
	info!("waiting for the host to send the share's secret");
	let mut secrets = share.secrets();
	let (events, mut watch_events) = mpsc::unbounded_channel();
	let (remaps, _) = watch::channel(String::new());
	let mut keeper = Keeper::new(share, timing);
	let initial = secrets.borrow_and_update().clone();
	if !kept.foreign(initial.as_ref()) {
		keeper.secret(initial);
	}
	let mut watching: Option<Pin<Box<dyn Future<Output = ()> + Send>>> = None;
	if kept.early {
		info!(
			"starting sbx-guestfs watch with the kept layout, so its root refuses local writes before the host maps the share"
		);
		watching = Some(Box::pin(keep_watching(
			layout.clone(),
			events.clone(),
			remaps.subscribe(),
			timing.restart,
		)));
	}
	let mut share_watch: Option<ShareWatch> = None;
	let mut running: Option<(Option<String>, Operation)> = None;
	loop {
		let next = if running.is_some() {
			None
		} else {
			keeper.next()
		};
		let deadline = keeper.deadline();
		tokio::select! {
			changed = secrets.changed() => {
				if changed.is_err() {
					return std::future::pending().await;
				}
				let latest = secrets.borrow_and_update().clone();
				if kept.foreign(latest.as_ref()) {
					continue;
				}
				keeper.secret(latest);
				if let Some((Some(value), _)) = &running
					&& keeper.replaces(value)
				{
					info!("a newer secret replaces the running map");
					running = None;
				}
			}
			Some(event) = watch_events.recv() => keeper.watched(event, running.is_some()),
			done = async { running.as_mut().expect("an operation runs").1.as_mut().await }, if running.is_some() => {
				running = None;
				if keeper.done(done) {
					if let Some((_, root)) = &keeper.mapped {
						remaps.send_replace(serde_json::json!({ "mapped": root }).to_string());
					}
					if let Some(backing) = &layout.backing {
						share_watch = Some(ShareWatch::open(
							backing.clone(),
							timing.restart,
							watcher.clone(),
						));
					}
					if watching.is_none() {
						watching = Some(Box::pin(keep_watching(
							layout.clone(),
							events.clone(),
							remaps.subscribe(),
							timing.restart,
						)));
					}
				}
			}
			() = async { watching.as_mut().expect("watching").as_mut().await }, if watching.is_some() => {
				watching = None;
			}
			() = async { share_watch.as_mut().expect("share watch").ended().await }, if share_watch.is_some() => {
				share_watch = None;
			}
			() = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
				if let Some(open) = share_watch.take() {
					open.close().await;
				}
				running = Some(keeper.start(&layout.program, &commands));
			}
			() = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => keeper.overdue(),
			() = async { let _ = kept.stop.as_mut().expect("a stop").wait_for(|stopped| *stopped).await; }, if kept.stop.is_some() => {
				if let Some(open) = share_watch.take() {
					open.close().await;
				}
				return;
			}
		}
	}
}

async fn torn_down(program: &Path, old: &ShareLayout, timing: Timing) {
	let layout = old.layout(program);
	match finished(
		program,
		&layout.remove,
		None,
		"sbx-guestfs remove",
		timing.map_timeout,
	)
	.await
	{
		Ok(out) => info!(root = %old.root, "removed the old layout's links: {}", out.trim()),
		Err(e) => warn!(root = %old.root, "removing the old layout's links failed: {}", e.message),
	}
	if let Some(commands) = &layout.share {
		cancelled(program, commands, timing.map_timeout).await;
	}
}

pub(crate) async fn keep_share(
	program: PathBuf,
	kept: Option<ShareLayout>,
	share: Arc<ShareState>,
	store: Option<LayoutStore>,
	timing: Timing,
	watcher: ShareWatcher,
) {
	let mut secrets = share.secrets();
	let mut current = kept.map(Arc::new);
	let mut early = current.is_some();
	share.set_current(current.clone());
	match &current {
		Some(layout) => info!(
			root = %layout.root,
			backing = %layout.unc(),
			"using the kept share layout; mapping it waits for the host's secret"
		),
		None => info!("no share layout yet, waiting for the host's configure_share"),
	}
	loop {
		let wanted = secrets
			.borrow_and_update()
			.as_ref()
			.and_then(|secret| secret.layout.clone());
		if let Some(wanted) = wanted
			&& current.as_deref() != Some(&*wanted)
		{
			if let Some(old) = current.take() {
				info!(from = %old.root, to = %wanted.root, "the host changed the share layout, removing the old one");
				torn_down(&program, &old, timing).await;
			}
			info!(
				root = %wanted.root,
				backing = %wanted.unc(),
				owned = ?wanted.owned,
				"the host set the share layout"
			);
			if let Some(store) = &store
				&& let Err(e) = store.save(&wanted)
			{
				warn!(
					path = %store.path().display(),
					"keeping the share layout failed, it holds until the service stops: {e}"
				);
			}
			current = Some(wanted);
			share.set_current(current.clone());
			early = false;
			continue;
		}
		let Some(layout) = current.clone() else {
			if secrets.changed().await.is_err() {
				return std::future::pending().await;
			}
			continue;
		};
		let (stop, stopping) = watch::channel(false);
		let running = keep_layout_while(
			layout.layout(&program),
			share.clone(),
			timing,
			watcher.clone(),
			Kept {
				layout: Some(layout.clone()),
				early,
				stop: Some(stopping),
			},
		);
		tokio::pin!(running);
		loop {
			tokio::select! {
				() = &mut running => return std::future::pending().await,
				changed = secrets.changed() => {
					if changed.is_err() {
						return std::future::pending().await;
					}
					let replaced = secrets
						.borrow()
						.as_ref()
						.and_then(|secret| secret.layout.as_ref())
						.is_some_and(|wanted| **wanted != *layout);
					if replaced {
						stop.send_replace(true);
						(&mut running).await;
						break;
					}
				}
			}
		}
	}
}

pub(crate) async fn supervise(program: PathBuf, args: Vec<OsString>, restart: Duration) {
	#[cfg(windows)]
	let job = remowt_endpoints::subprocess::job::Job::new()
		.inspect_err(|e| warn!("no job object for {}: {e}", program.display()))
		.ok();
	loop {
		let spawned = Command::new(&program)
			.args(&args)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.spawn();
		match spawned {
			Ok(mut child) => {
				#[cfg(windows)]
				if let Some(job) = &job
					&& let Err(e) = job.assign(&child)
				{
					warn!("{} runs outside the job object: {e}", program.display());
				}
				let stdout = child.stdout.take();
				let stderr = child.stderr.take();
				let (status, (), ()) = tokio::join!(
					child.wait(),
					relay(stdout, &program, false),
					relay(stderr, &program, true)
				);
				warn!(
					"{} ended ({status:?}), starting it again in {restart:?}",
					program.display()
				);
			}
			Err(e) => warn!(
				"starting {} failed, trying again in {restart:?}: {e}",
				program.display()
			),
		}
		sleep(restart).await;
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::os::unix::fs::PermissionsExt as _;

	use bifrostlink::Rtt;
	use clap::Parser;
	use remowt_link_shared::generated::remowt::guest::Error as GuestError;
	use remowt_link_shared::generated::remowt::guest::service::{
		Client as GuestClient, Server as _,
	};
	use remowt_link_shared::port::child_port;
	use remowt_link_shared::{Address, BifConfig, ConnId};
	use tokio::time::timeout;

	use super::*;
	use crate::share::Guest;

	#[derive(Parser)]
	struct Cli {
		#[command(flatten)]
		args: ServiceArgs,
	}

	fn parse(args: &[&str]) -> Result<ServiceArgs, clap::Error> {
		Cli::try_parse_from(std::iter::once("service").chain(args.iter().copied())).map(|c| c.args)
	}

	fn strings(args: &[OsString]) -> Vec<&str> {
		args.iter().map(|a| a.to_str().expect("utf-8")).collect()
	}

	#[test]
	fn the_arguments_survive_the_service_command_line() {
		let args = parse(&[
			"--serial",
			"org.remowt.agent",
			"--log",
			r"C:\Windows\Temp\remowt agent.log",
			"--guestfs",
			r"C:\sbx\sbx-guestfs.exe",
			"--layout-root",
			r"D:\ws\project",
			"--layout-backing=-backing",
			"--layout-owned",
			"target",
			"--layout-owned",
			"a,b",
			"--share-server",
			"10.0.2.2",
			"--share-name",
			"ws",
			"--share-port",
			"4450",
			"--share-user",
			"vm",
		])
		.expect("parsed");
		let again =
			Cli::try_parse_from(std::iter::once(OsString::from("service")).chain(args.to_args()))
				.expect("parsed again")
				.args;
		assert_eq!(again, args);
		let layout = args.layout().expect("a layout");
		assert_eq!(
			args.share_layout(),
			None,
			"a backing other than \\\\server\\share has no share layout"
		);
		assert_eq!(layout.program, PathBuf::from(r"C:\sbx\sbx-guestfs.exe"));
		assert_eq!(
			strings(&layout.watch),
			[
				"watch",
				"--apply",
				r"--root=D:\ws\project",
				"--backing=-backing",
				"--owned=target",
				"--owned=a,b",
			]
		);
		let share = layout.share.expect("a share");
		let args = [
			"--server=10.0.2.2",
			"--share=ws",
			"--port=4450",
			"--user=vm",
		];
		assert_eq!(strings(&share.map), [&["map"][..], &args].concat());
		assert_eq!(strings(&share.unmap), [&["unmap"][..], &args].concat());
		assert_eq!(
			strings(&layout.remove),
			[
				"remove",
				r"--root=D:\ws\project",
				"--backing=-backing",
				"--owned=target",
				"--owned=a,b",
			]
		);
		assert_eq!(parse(&["--pipe", "remowt"]).expect("parsed").layout(), None);
	}

	#[test]
	fn a_service_may_have_sbx_guestfs_and_no_layout() {
		let args = parse(&[
			"--serial",
			"org.remowt.agent",
			"--guestfs",
			r"C:\sbx\sbx-guestfs.exe",
			"--log",
			r"C:\Windows\Temp\remowt-service.log",
		])
		.expect("parsed");
		assert_eq!(args.layout(), None);
		assert_eq!(args.share_layout(), None);
		assert_eq!(args.guestfs, Some(PathBuf::from(r"C:\sbx\sbx-guestfs.exe")));
		let again =
			Cli::try_parse_from(std::iter::once(OsString::from("service")).chain(args.to_args()))
				.expect("parsed again")
				.args;
		assert_eq!(again, args);
		assert!(parse(&["--pipe", "p", "--guestfs", "g", "--layout-owned", "target"]).is_err());
		assert!(
			parse(&[
				"--pipe",
				"p",
				"--guestfs",
				"g",
				"--share-server",
				"s",
				"--share-name",
				"n",
				"--share-user",
				"u"
			])
			.is_err()
		);
	}

	#[test]
	fn install_flags_whose_backing_is_the_share_are_a_share_layout() {
		let args = parse(&[
			"--pipe",
			"p",
			"--guestfs",
			"g",
			"--layout-root",
			r"D:\e1\project",
			"--layout-backing",
			r"\\192.168.49.1\project",
			"--layout-owned",
			"target",
			"--share-server",
			"192.168.49.1",
			"--share-name",
			"project",
			"--share-port",
			"8457",
			"--share-user",
			"remowt",
		])
		.expect("parsed");
		let layout = args.share_layout().expect("a share layout");
		assert_eq!(layout.root, r"D:\e1\project");
		assert_eq!(layout.unc(), r"\\192.168.49.1\project");
		assert_eq!(layout.owned, ["target"]);
		assert_eq!(layout.backing.port, Some(8457));
		assert_eq!(
			layout.layout(Path::new("g")).watch,
			args.layout().expect("layout").watch
		);
	}

	#[test]
	fn the_arguments_need_one_transport_and_a_whole_layout() {
		let layout = [
			"--guestfs",
			"g",
			"--layout-root",
			"r",
			"--layout-backing",
			"b",
		];
		let with = |extra: &[&'static str]| {
			let mut args = vec!["--pipe", "p"];
			args.extend(layout);
			args.extend(extra);
			parse(&args)
		};
		assert!(parse(&[]).is_err());
		assert!(parse(&["--serial", "a", "--pipe", "b"]).is_err());
		assert!(parse(&["--pipe", "b", "--layout-root", "r", "--layout-backing", "b"]).is_err());
		assert!(parse(&["--pipe", "b", "--guestfs", "g", "--layout-root", "r"]).is_err());
		assert!(
			parse(&[
				"--pipe",
				"b",
				"--share-server",
				"s",
				"--share-name",
				"n",
				"--share-user",
				"u"
			])
			.is_err()
		);
		assert!(with(&["--share-server", "s", "--share-name", "n"]).is_err());
		assert!(with(&["--share-name", "n"]).is_err());
		assert!(with(&["--layout-local", "l"]).is_err());
		assert!(with(&[]).is_ok());
		assert!(
			with(&[
				"--share-server",
				"s",
				"--share-name",
				"n",
				"--share-user",
				"u"
			])
			.is_ok()
		);
	}

	#[test]
	fn sbx_guestfs_events_are_read() {
		let event = |line: &str| serde_json::from_str::<GuestfsEvent>(line).ok();
		assert_eq!(
			event(r#"{"event":"applied","api":"CreateBindLink"}"#),
			Some(GuestfsEvent::Applied {
				api: "CreateBindLink".to_owned(),
				kept: None
			})
		);
		assert_eq!(
			event(r#"{"event":"applied","api":"CreateBindLink","kept":true}"#),
			Some(GuestfsEvent::Applied {
				api: "CreateBindLink".to_owned(),
				kept: Some(true)
			})
		);
		assert_eq!(
			event(r#"{"event":"apply-failed","code":53,"message":"not found"}"#),
			Some(GuestfsEvent::ApplyFailed {
				code: Some(53),
				message: "not found".to_owned()
			})
		);
		assert_eq!(
			event(r#"{"event":"apply-failed","code":null,"message":"no"}"#),
			Some(GuestfsEvent::ApplyFailed {
				code: None,
				message: "no".to_owned()
			})
		);
		assert_eq!(
			event(r#"{"event":"changed","kind":"create","paths":["D:\\ws\\p\\target\\x"]}"#),
			Some(GuestfsEvent::Changed {
				kind: "create".to_owned(),
				paths: vec![PathBuf::from(r"D:\ws\p\target\x")]
			})
		);
		assert_eq!(
			event(r#"{"event":"remade","dir":"D:\\ws\\p\\target"}"#),
			Some(GuestfsEvent::Remade {
				dir: PathBuf::from(r"D:\ws\p\target")
			})
		);
		assert_eq!(
			event(r#"{"event":"error","message":"no"}"#),
			Some(GuestfsEvent::Error {
				message: "no".to_owned()
			})
		);
		assert_eq!(
			event(
				r#"{"event":"share-lost","backing":"\\\\s\\ws\\p","code":67,"message":"The network name cannot be found. (os error 67)"}"#
			),
			Some(GuestfsEvent::ShareLost {
				backing: PathBuf::from(r"\\s\ws\p"),
				code: Some(67),
				message: "The network name cannot be found. (os error 67)".to_owned(),
				started_ms: None
			})
		);
		assert_eq!(
			event(
				r#"{"event":"share-lost","backing":"b","code":1326,"message":"m","started_ms":1796800000000}"#
			),
			Some(GuestfsEvent::ShareLost {
				backing: PathBuf::from("b"),
				code: Some(1326),
				message: "m".to_owned(),
				started_ms: Some(1_796_800_000_000)
			})
		);
		assert_eq!(
			event(r#"{"event":"share-lost","backing":"/ws/p","code":null,"message":"gone"}"#),
			Some(GuestfsEvent::ShareLost {
				backing: PathBuf::from("/ws/p"),
				code: None,
				message: "gone".to_owned(),
				started_ms: None
			})
		);
		assert_eq!(event(r#"{"mapped":"Z:"}"#), None);
	}

	fn script(dir: &Path, body: &str) -> PathBuf {
		let path = dir.join("fake-guestfs");
		std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write");
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
		path
	}

	fn runs(path: &Path) -> Vec<String> {
		std::fs::read_to_string(path)
			.unwrap_or_default()
			.lines()
			.map(str::to_owned)
			.collect()
	}

	async fn until_runs(path: &Path, count: usize) {
		timeout(Duration::from_secs(10), async {
			while runs(path).len() < count {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the program ran");
	}

	#[tokio::test]
	async fn the_supervisor_starts_the_program_again_when_it_ends() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let program = script(
			dir.path(),
			&format!("echo \"$@\" >> {}; echo applied; exit 1", log.display()),
		);
		let args = vec![
			program.into(),
			OsString::from("watch"),
			OsString::from("--apply"),
		];
		let _ = timeout(
			Duration::from_secs(2),
			supervise(PathBuf::from("sh"), args, Duration::from_millis(100)),
		)
		.await;
		let lines = runs(&log);
		assert!(lines.len() >= 2, "{lines:?}");
		assert!(lines.iter().all(|l| *l == "watch --apply"), "{lines:?}");
	}

	#[tokio::test]
	async fn the_program_dies_with_its_supervisor() {
		let dir = tempfile::tempdir().expect("tempdir");
		let pid_file = dir.path().join("pid");
		let program = script(
			dir.path(),
			&format!("echo $$ > {}; exec sleep 600", pid_file.display()),
		);
		let task = tokio::spawn(supervise(
			PathBuf::from("sh"),
			vec![program.into()],
			RESTART,
		));
		let pid: u32 = timeout(Duration::from_secs(10), async {
			loop {
				if let Ok(text) = std::fs::read_to_string(&pid_file)
					&& let Ok(pid) = text.trim().parse()
				{
					return pid;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the program started");
		task.abort();
		let _ = task.await;
		let gone = timeout(Duration::from_secs(10), async {
			loop {
				let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
				let running = stat
					.rsplit_once(')')
					.is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'));
				if !running {
					return;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await;
		assert!(
			gone.is_ok(),
			"the supervised program outlived its supervisor"
		);
	}

	fn guest_script(dir: &Path, log: &Path) -> PathBuf {
		script(
			dir,
			&format!(
				r#"echo "$* secret=$SBX_GUESTFS_SECRET" >> {log}
fail() {{ echo "{{\"code\":$2,\"failed\":\"$1\",\"message\":\"failed (os error $2)\"}}"; echo "Error: failed (os error $2)" >&2; exit 1; }}
lost() {{ if [ -n "$2" ]; then echo "{{\"event\":\"share-lost\",\"backing\":\"b\",\"code\":$1,\"message\":\"lost\",\"started_ms\":$2}}"; else echo "{{\"event\":\"share-lost\",\"backing\":\"b\",\"code\":$1,\"message\":\"lost\"}}"; fi; }}
case "$1" in
watch)
	echo $$ > {dir}/watch.pid
	exec 3<&0
	(while read -r line; do echo "$line" >> {dir}/remaps; case "$line" in *'"mapped"'*) rm -f {dir}/backoff ;; esac; done) <&3 >/dev/null 2>&1 &
	while [ -e {dir}/hold ]; do sleep 0.05; done
	if [ -e {dir}/noapply ]; then echo 'Error: creating the bind link failed' >&2; exit 1; fi
	while [ -e {dir}/applyfail ]; do echo "{{\"event\":\"apply-failed\",\"code\":$(cat {dir}/applyfail),\"message\":\"applying failed\"}}"; sleep 0.1; done
	echo '{{"event":"applied","api":"Fake","kept":false}}'
	while true; do
		if [ -e {dir}/break ]; then rm {dir}/break; echo '{{"event":"error","message":"access denied"}}'; fi
		if [ -e {dir}/failing ] && [ ! -e {dir}/backoff ]; then read -r code started < {dir}/failing; rm {dir}/failing; touch {dir}/backoff; lost "$code" "$started"; fi
		if [ -e {dir}/lost ]; then read -r code started < {dir}/lost; rm {dir}/lost; lost "$code" "$started"; fi
		if [ -e {dir}/losing ]; then lost "$(cat {dir}/losing)"; fi
		if [ -e {dir}/quit ]; then rm {dir}/quit; exit 1; fi
		sleep 0.05
	done ;;
map)
	echo $$ > {dir}/map.pid
	if [ "$SBX_GUESTFS_SECRET" = hang ]; then exec sleep 600; fi
	if [ -e {dir}/slow ]; then sleep "$(cat {dir}/slow)"; fi
	if [ -e {dir}/old ]; then echo 'Error: old' >&2; exit 1; fi
	if [ -e {dir}/locked ]; then fail map 1909; fi
	if [ -e {dir}/connection ]; then
		if [ "$(cat {dir}/connection)" != "$SBX_GUESTFS_SECRET" ]; then fail map 1219; fi
	else
		case " $(cat {dir}/server 2>/dev/null || echo right rotated) " in
		*" $SBX_GUESTFS_SECRET "*) ;;
		*) fail map 1326 ;;
		esac
		echo "$SBX_GUESTFS_SECRET" > {dir}/connection
	fi
	mkdir -p {dir}/backing
	echo '{{"mapped":"Z:"}}' ;;
unmap)
	if [ ! -e {dir}/connection ]; then fail unmap 2250; fi
	rm {dir}/connection
	echo '{{"unmapped":true}}' ;;
remove)
	echo '{{"removed":true}}' ;;
esac"#,
				log = log.display(),
				dir = dir.display(),
			),
		)
	}

	fn sharing(dir: &Path, log: &Path) -> Layout {
		Layout {
			program: PathBuf::from("sh"),
			share: Some(ShareCommands {
				map: vec![
					guest_script(dir, log).into(),
					"map".into(),
					"--server=s".into(),
					"--user=u".into(),
				],
				unmap: vec![
					dir.join("fake-guestfs").into(),
					"unmap".into(),
					"--server=s".into(),
					"--user=u".into(),
				],
			}),
			watch: vec![
				dir.join("fake-guestfs").into(),
				"watch".into(),
				"--apply".into(),
			],
			remove: vec![dir.join("fake-guestfs").into(), "remove".into()],
			backing: Some(dir.join("backing")),
		}
	}

	fn timing(restart_ms: u64, map_timeout_ms: u64) -> Timing {
		Timing {
			restart: Duration::from_millis(restart_ms),
			map_timeout: Duration::from_millis(map_timeout_ms),
			lockout: Duration::from_millis(600),
			settle: Duration::from_millis(50),
			rejected_retry: Duration::from_secs(5),
			failure_cache: Duration::from_secs(2),
			apply_limit: Duration::from_secs(5),
		}
	}

	const UNMAP: &str = "unmap --server=s --user=u secret=";
	const MAPPED: &str = "map --server=s --user=u secret=right";
	const ROTATED: &str = "map --server=s --user=u secret=rotated";
	const WRONG: &str = "map --server=s --user=u secret=wrong";
	const WATCHING: &str = "watch --apply secret=";

	async fn pid_in(path: &Path) -> u32 {
		timeout(Duration::from_secs(10), async {
			loop {
				if let Ok(text) = std::fs::read_to_string(path)
					&& let Ok(pid) = text.trim().parse()
				{
					return pid;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the pid was written")
	}

	fn running(pid: u32) -> bool {
		std::fs::read_to_string(format!("/proc/{pid}/stat"))
			.ok()
			.and_then(|stat| {
				stat.rsplit_once(')')
					.map(|(_, rest)| rest.trim_start().to_owned())
			})
			.is_some_and(|rest| !rest.starts_with('Z'))
	}

	async fn gone(pid: u32) -> bool {
		timeout(Duration::from_secs(10), async {
			while running(pid) {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.is_ok()
	}

	async fn send(share: &Arc<ShareState>, secret: &str) -> Result<String, GuestError> {
		timeout(
			Duration::from_secs(10),
			Guest(Some(share.clone())).map_share(Address::User, secret.to_owned()),
		)
		.await
		.expect("answered in time")
		.expect("served")
	}

	fn failed_with(answer: Result<String, GuestError>, needle: &str) {
		match answer {
			Err(GuestError::Map(message)) => assert!(message.contains(needle), "{message}"),
			other => panic!("{other:?}"),
		}
	}

	struct Running {
		dir: tempfile::TempDir,
		log: PathBuf,
		share: Arc<ShareState>,
		task: tokio::task::JoinHandle<()>,
	}

	impl Running {
		fn start(timing: Timing) -> Self {
			Self::watched(timing, os_watcher())
		}

		fn watched(timing: Timing, watcher: ShareWatcher) -> Self {
			let dir = tempfile::tempdir().expect("tempdir");
			let log = dir.path().join("runs");
			let share = ShareState::new();
			let task = tokio::spawn(keep_layout_watching(
				sharing(dir.path(), &log),
				share.clone(),
				timing,
				watcher,
			));
			Self {
				dir,
				log,
				share,
				task,
			}
		}

		fn path(&self, name: &str) -> PathBuf {
			self.dir.path().join(name)
		}

		fn touch(&self, name: &str, content: &str) {
			std::fs::write(self.path(name), content).expect("write");
		}

		fn runs(&self) -> Vec<String> {
			runs(&self.log)
		}

		async fn mapped(&self) -> u32 {
			assert_eq!(send(&self.share, "right").await, Ok("Z:".to_owned()));
			until_runs(&self.log, 2).await;
			pid_in(&self.path("watch.pid")).await
		}

		async fn stop(self) {
			self.task.abort();
			let _ = self.task.await;
		}

		async fn restarted(self, timing: Timing) -> Self {
			self.task.abort();
			let _ = self.task.await;
			let share = ShareState::new();
			let task = tokio::spawn(keep_layout(
				sharing(self.dir.path(), &self.log),
				share.clone(),
				timing,
			));
			Self {
				share,
				task,
				..self
			}
		}
	}

	#[tokio::test]
	async fn the_secret_reaches_only_the_map_child_and_the_links_follow_the_map() {
		let t = Running::start(timing(100, 5000));
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), Vec::<String>::new(), "ran before the secret came");
		t.mapped().await;
		assert_eq!(t.runs(), [MAPPED, WATCHING]);
		assert!(std::env::var_os(SECRET_ENV).is_none());
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		sleep(Duration::from_millis(200)).await;
		assert_eq!(t.runs().len(), 2, "mapped again: {:?}", t.runs());
		t.stop().await;
	}

	#[tokio::test]
	async fn the_host_is_answered_only_once_the_link_is_made() {
		let t = Running::start(timing(100, 5000));
		t.touch("hold", "");
		let share = t.share.clone();
		let answer = tokio::spawn(async move { send(&share, "right").await });
		until_runs(&t.log, 2).await;
		sleep(Duration::from_millis(400)).await;
		assert!(!answer.is_finished(), "answered before the link was made");
		std::fs::remove_file(t.path("hold")).expect("release");
		assert_eq!(answer.await.expect("joined"), Ok("Z:".to_owned()));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_rejected_password_is_tried_again_only_after_its_spacing_or_a_late_resend() {
		let t = Running::start(Timing {
			rejected_retry: Duration::from_millis(900),
			failure_cache: Duration::from_millis(400),
			..timing(100, 5000)
		});
		failed_with(send(&t.share, "wrong").await, "(1326)");
		let rejected = std::time::Instant::now();
		let early = std::time::Instant::now();
		failed_with(send(&t.share, "wrong").await, "rejected");
		assert!(early.elapsed() < Duration::from_millis(300));
		assert_eq!(t.runs(), [WRONG]);
		sleep(Duration::from_millis(500).saturating_sub(rejected.elapsed())).await;
		failed_with(send(&t.share, "wrong").await, "(1326)");
		let again = std::time::Instant::now();
		assert_eq!(t.runs(), [WRONG, WRONG]);
		sleep(Duration::from_millis(600)).await;
		assert_eq!(
			t.runs().len(),
			2,
			"tried before its spacing: {:?}",
			t.runs()
		);
		until_runs(&t.log, 3).await;
		assert!(
			again.elapsed() >= Duration::from_millis(850),
			"{:?}",
			again.elapsed()
		);
		assert_eq!(t.runs(), [WRONG, WRONG, WRONG]);
		t.mapped().await;
		assert_eq!(t.runs(), [WRONG, WRONG, WRONG, MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_rejected_password_maps_again_on_its_own_once_the_share_takes_it() {
		let t = Running::start(Timing {
			rejected_retry: Duration::from_millis(600),
			..timing(100, 5000)
		});
		let watch = t.mapped().await;
		t.touch("server", "rotated");
		t.touch("lost", "1326");
		until_runs(&t.log, 3).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP]);
		std::fs::remove_file(t.path("server")).expect("found");
		until_runs(&t.log, 4).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP, MAPPED]);
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert!(running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn an_older_sbx_guestfs_is_reported_and_not_retried() {
		let t = Running::start(timing(100, 5000));
		t.touch("old", "");
		failed_with(send(&t.share, "right").await, "older than 912fb3f7");
		sleep(Duration::from_millis(500)).await;
		assert_eq!(t.runs(), [MAPPED]);
		std::fs::remove_file(t.path("old")).expect("found");
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert_eq!(t.runs(), [MAPPED, MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_failed_apply_answers_the_host_with_its_code_and_a_later_one_links() {
		let t = Running::start(timing(100, 5000));
		t.touch("applyfail", "53");
		let asked = std::time::Instant::now();
		failed_with(send(&t.share, "right").await, "(53)");
		assert!(
			asked.elapsed() < Duration::from_secs(2),
			"{:?}",
			asked.elapsed()
		);
		std::fs::remove_file(t.path("applyfail")).expect("found");
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert_eq!(t.runs(), [MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_share_lost_from_a_check_older_than_the_map_is_ignored_and_a_newer_one_acted_on() {
		let t = Running::start(Timing {
			settle: Duration::from_secs(10),
			..timing(10_000, 5000)
		});
		let before = now_ms();
		let watch = t.mapped().await;
		t.touch("lost", &format!("1326 {}", before - 1));
		sleep(Duration::from_millis(400)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING], "acted on a stale check");
		t.touch("lost", &format!("1326 {}", now_ms()));
		until_runs(&t.log, 3).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP]);
		assert!(running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_link_that_is_not_made_in_time_is_answered_with_an_error() {
		let t = Running::start(Timing {
			apply_limit: Duration::from_millis(300),
			..timing(100, 5000)
		});
		t.touch("hold", "");
		let asked = std::time::Instant::now();
		failed_with(send(&t.share, "right").await, "not made within");
		assert!(
			asked.elapsed() >= Duration::from_millis(280),
			"{:?}",
			asked.elapsed()
		);
		std::fs::remove_file(t.path("hold")).expect("found");
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert_eq!(t.runs(), [MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_hung_map_is_stopped_after_its_bound() {
		let t = Running::start(timing(10_000, 300));
		let started = std::time::Instant::now();
		failed_with(send(&t.share, "hang").await, "did not finish");
		assert!(
			started.elapsed() < Duration::from_secs(2),
			"{:?}",
			started.elapsed()
		);
		let hung = pid_in(&t.path("map.pid")).await;
		assert!(gone(hung).await, "the hung map survived its bound");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_new_secret_replaces_a_hung_map_at_once() {
		let t = Running::start(timing(10_000, 10_000));
		let share = t.share.clone();
		let hanging = tokio::spawn(async move { send(&share, "hang").await });
		let hung = pid_in(&t.path("map.pid")).await;
		let replaced = std::time::Instant::now();
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert!(
			replaced.elapsed() < Duration::from_secs(1),
			"{:?}",
			replaced.elapsed()
		);
		assert!(gone(hung).await, "the replaced map survived");
		assert_eq!(hanging.await.expect("joined"), Ok("Z:".to_owned()));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_silent_watch_keeps_the_link_through_a_loss_and_the_share_is_mapped_again() {
		let t = Running::start(timing(200, 5000));
		let watch = t.mapped().await;
		t.touch("lost", "53");
		until_runs(&t.log, 3).await;
		sleep(Duration::from_millis(400)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, MAPPED]);
		assert!(running(watch), "the watch was stopped");
		assert_eq!(pid_in(&t.path("watch.pid")).await, watch);
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		t.touch("lost", "67");
		until_runs(&t.log, 4).await;
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, MAPPED, MAPPED]);
		assert!(running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_lasting_loss_is_mapped_again_at_most_once_per_interval() {
		let t = Running::start(timing(400, 5000));
		let watch = t.mapped().await;
		t.touch("losing", "53");
		sleep(Duration::from_millis(1300)).await;
		std::fs::remove_file(t.path("losing")).expect("found");
		sleep(Duration::from_millis(500)).await;
		let all = t.runs();
		let maps = all[2..].iter().filter(|run| *run == MAPPED).count();
		assert!((2..=5).contains(&maps), "{all:?}");
		assert!(all[2..].iter().all(|run| run == MAPPED), "{all:?}");
		assert!(running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_rejected_password_on_a_live_share_cancels_the_connection_and_waits_for_a_new_one() {
		let t = Running::start(timing(200, 5000));
		let watch = t.mapped().await;
		t.touch("server", "rotated");
		t.touch("lost", "1326");
		until_runs(&t.log, 3).await;
		sleep(Duration::from_millis(600)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP]);
		assert!(!t.path("connection").exists());
		failed_with(send(&t.share, "right").await, "rejected");
		assert_eq!(t.runs().len(), 3, "{:?}", t.runs());
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP, ROTATED]);
		assert!(running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_map_during_the_watchs_back_off_reaches_its_stdin_so_a_second_change_is_seen_at_once()
	{
		let t = Running::start(timing(10_000, 5000));
		let watch = t.mapped().await;
		t.touch("server", "rotated");
		t.touch("failing", &format!("1326 {}", now_ms()));
		until_runs(&t.log, 3).await;
		assert!(t.path("backoff").exists());
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		let mapped = std::time::Instant::now();
		timeout(Duration::from_secs(2), async {
			while t.path("backoff").exists() {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the watch's back-off ended");
		assert!(
			mapped.elapsed() < Duration::from_millis(500),
			"{:?}",
			mapped.elapsed()
		);
		assert_eq!(runs(&t.path("remaps")), [r#"{"mapped":"Z:"}"#]);
		t.touch("server", "third");
		t.touch("failing", &format!("1326 {}", now_ms()));
		until_runs(&t.log, 5).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP, ROTATED, UNMAP]);
		assert!(running(watch), "the watch was stopped");
		assert_eq!(runs(&t.path("remaps")).len(), 1);
		t.stop().await;
	}

	struct Watches {
		opened: std::sync::Mutex<Vec<PathBuf>>,
		closed: std::sync::atomic::AtomicUsize,
	}

	struct Closes(Arc<Watches>);

	impl Drop for Closes {
		fn drop(&mut self) {
			self.0
				.closed
				.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		}
	}

	fn recording(log: Option<PathBuf>) -> (Arc<Watches>, ShareWatcher) {
		let watches = Arc::new(Watches {
			opened: std::sync::Mutex::new(Vec::new()),
			closed: std::sync::atomic::AtomicUsize::new(0),
		});
		let held = watches.clone();
		let note = move |line: &str| {
			if let Some(log) = &log {
				use std::io::Write as _;
				let mut file = std::fs::OpenOptions::new()
					.create(true)
					.append(true)
					.open(log)
					.expect("log");
				writeln!(file, "{line}").expect("logged");
			}
		};
		let watcher: ShareWatcher = Arc::new(move |path, mut stop| {
			held.opened.lock().expect("opened").push(path);
			note(SHARE_WATCH_OPEN);
			let closes = Closes(held.clone());
			let note = note.clone();
			Box::pin(async move {
				let _closes = closes;
				let _ = stop.wait_for(|stopped| *stopped).await;
				note(SHARE_WATCH_CLOSED);
				crate::share_watch::WatchEnd {
					completions: 0,
					error: std::io::Error::other("stopped"),
				}
			})
		});
		(watches, watcher)
	}

	const SHARE_WATCH_OPEN: &str = "share watch open";
	const SHARE_WATCH_CLOSED: &str = "share watch closed";

	impl Watches {
		fn counts(&self) -> (usize, usize) {
			(
				self.opened.lock().expect("opened").len(),
				self.closed.load(std::sync::atomic::Ordering::SeqCst),
			)
		}
	}

	#[tokio::test]
	async fn the_share_is_watched_after_each_map_and_not_before() {
		let (watches, watcher) = recording(None);
		let t = Running::watched(timing(10_000, 5000), watcher);
		sleep(Duration::from_millis(300)).await;
		assert_eq!(watches.counts(), (0, 0), "watched before the map");
		t.mapped().await;
		assert_eq!(watches.counts(), (1, 0));
		assert_eq!(watches.opened.lock().expect("opened")[0], t.path("backing"));
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert_eq!(watches.counts(), (1, 0), "watched again without a map");
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		assert_eq!(t.runs(), [MAPPED, WATCHING, ROTATED, UNMAP, ROTATED]);
		assert_eq!(
			watches.counts(),
			(2, 1),
			"the remap did not open the watch again"
		);
		t.stop().await;
		assert_eq!(watches.counts(), (2, 2), "the watch outlived its layout");
	}

	#[tokio::test]
	async fn the_watch_on_the_share_is_closed_before_another_password_cancels_the_connection() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let (watches, watcher) = recording(Some(log.clone()));
		let share = ShareState::new();
		let task = tokio::spawn(keep_layout_watching(
			sharing(dir.path(), &log),
			share.clone(),
			timing(10_000, 5000),
			watcher,
		));
		assert_eq!(send(&share, "right").await, Ok("Z:".to_owned()));
		assert_eq!(send(&share, "rotated").await, Ok("Z:".to_owned()));
		let all = runs(&log);
		let at = |line: &str| all.iter().position(|run| run == line);
		let closed = at(SHARE_WATCH_CLOSED).expect("the watch was closed");
		assert!(at(SHARE_WATCH_OPEN).expect("opened") < closed, "{all:?}");
		assert_eq!(
			&all[closed..],
			[
				SHARE_WATCH_CLOSED,
				ROTATED,
				UNMAP,
				ROTATED,
				SHARE_WATCH_OPEN
			],
			"{all:?}"
		);
		assert_eq!(watches.counts(), (2, 1));
		task.abort();
		let _ = task.await;
	}

	#[tokio::test]
	async fn a_rejected_password_closes_the_watch_before_the_connection_is_cancelled() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let (_, watcher) = recording(Some(log.clone()));
		let share = ShareState::new();
		let task = tokio::spawn(keep_layout_watching(
			sharing(dir.path(), &log),
			share.clone(),
			timing(10_000, 5000),
			watcher,
		));
		assert_eq!(send(&share, "right").await, Ok("Z:".to_owned()));
		std::fs::write(dir.path().join("server"), "rotated").expect("write");
		std::fs::write(dir.path().join("lost"), "1326").expect("write");
		until_runs(&log, 5).await;
		let all = runs(&log);
		let closed = all
			.iter()
			.position(|run| run == SHARE_WATCH_CLOSED)
			.expect("closed");
		assert_eq!(
			&all[closed..closed + 2],
			[SHARE_WATCH_CLOSED, UNMAP],
			"{all:?}"
		);
		task.abort();
		let _ = task.await;
	}

	#[tokio::test]
	async fn a_lost_share_mapped_again_opens_the_watch_again() {
		let (watches, watcher) = recording(None);
		let t = Running::watched(timing(200, 5000), watcher);
		t.mapped().await;
		t.touch("lost", "53");
		until_runs(&t.log, 3).await;
		timeout(Duration::from_secs(5), async {
			while watches.counts() != (2, 1) {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the watch was opened again after the map");
		assert_eq!(t.runs(), [MAPPED, WATCHING, MAPPED]);
		t.stop().await;
	}

	fn layout_at(root: &str, share: &str) -> ShareLayout {
		ShareLayout::checked(
			root,
			Backing {
				server: "s".to_owned(),
				port: None,
				share: share.to_owned(),
				user: "u".to_owned(),
			},
			vec!["target".to_owned()],
		)
		.expect("valid")
	}

	fn first() -> ShareLayout {
		layout_at(r"D:\a", "p")
	}

	fn second() -> ShareLayout {
		layout_at(r"D:\b", "q")
	}

	fn map_of(layout: &ShareLayout, secret: &str) -> String {
		format!(
			"map --server=s --share={} --user=u secret={secret}",
			layout.backing.share
		)
	}

	fn unmap_of(layout: &ShareLayout) -> String {
		format!(
			"unmap --server=s --share={} --user=u secret=",
			layout.backing.share
		)
	}

	fn watch_of(layout: &ShareLayout) -> String {
		format!(
			r"watch --apply --root={} --backing={} --owned=target secret=",
			layout.root,
			layout.unc()
		)
	}

	fn remove_of(layout: &ShareLayout) -> String {
		format!(
			r"remove --root={} --backing={} --owned=target secret=",
			layout.root,
			layout.unc()
		)
	}

	async fn configure(
		share: &Arc<ShareState>,
		layout: &ShareLayout,
		secret: &str,
	) -> Result<String, GuestError> {
		timeout(
			Duration::from_secs(10),
			Guest(Some(share.clone())).configure_share(
				Address::User,
				layout.root.clone(),
				remowt_link_shared::generated::remowt::guest::ShareBacking {
					server: layout.backing.server.clone(),
					port: layout.backing.port,
					share: layout.backing.share.clone(),
					user: layout.backing.user.clone(),
				},
				layout.owned.clone(),
				secret.to_owned(),
			),
		)
		.await
		.expect("answered in time")
		.expect("served")
	}

	struct Configured {
		dir: tempfile::TempDir,
		log: PathBuf,
		share: Arc<ShareState>,
		store: PathBuf,
		task: tokio::task::JoinHandle<()>,
	}

	impl Configured {
		fn start(timing: Timing, kept: Option<ShareLayout>) -> Self {
			let dir = tempfile::tempdir().expect("tempdir");
			let log = dir.path().join("runs");
			let program = guest_script(dir.path(), &log);
			let store = dir.path().join("store").join("share-layout.json");
			if let Some(kept) = &kept {
				LayoutStore::new(store.clone()).save(kept).expect("kept");
			}
			let share = ShareState::configurable();
			let task = tokio::spawn(keep_share(
				program,
				LayoutStore::new(store.clone()).load(),
				share.clone(),
				Some(LayoutStore::new(store.clone())),
				timing,
				os_watcher(),
			));
			Self {
				dir,
				log,
				share,
				store,
				task,
			}
		}

		fn path(&self, name: &str) -> PathBuf {
			self.dir.path().join(name)
		}

		fn runs(&self) -> Vec<String> {
			runs(&self.log)
		}

		fn kept(&self) -> Option<ShareLayout> {
			LayoutStore::new(self.store.clone()).load()
		}

		async fn stop(self) {
			self.task.abort();
			let _ = self.task.await;
		}
	}

	#[tokio::test]
	async fn a_service_without_a_layout_maps_and_keeps_the_one_the_host_configures() {
		let t = Configured::start(timing(100, 5000), None);
		sleep(Duration::from_millis(200)).await;
		assert_eq!(send(&t.share, "right").await, Err(GuestError::NoShare));
		assert_eq!(t.runs(), Vec::<String>::new(), "ran without a layout");
		assert_eq!(
			configure(&t.share, &first(), "right").await,
			Ok("Z:".to_owned())
		);
		assert_eq!(t.runs(), [map_of(&first(), "right"), watch_of(&first())]);
		assert_eq!(t.kept(), Some(first()));
		let kept = std::fs::read_to_string(&t.store).expect("kept");
		assert!(!kept.contains("right"), "the secret was kept: {kept}");
		assert_eq!(
			configure(&t.share, &first(), "right").await,
			Ok("Z:".to_owned())
		);
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		sleep(Duration::from_millis(200)).await;
		assert_eq!(t.runs().len(), 2, "mapped again: {:?}", t.runs());
		t.stop().await;
	}

	#[tokio::test]
	async fn the_same_layout_with_another_secret_maps_as_map_share_does() {
		let t = Configured::start(timing(10_000, 5000), None);
		let watch = {
			assert_eq!(
				configure(&t.share, &first(), "right").await,
				Ok("Z:".to_owned())
			);
			pid_in(&t.path("watch.pid")).await
		};
		assert_eq!(
			configure(&t.share, &first(), "rotated").await,
			Ok("Z:".to_owned())
		);
		assert_eq!(
			t.runs(),
			[
				map_of(&first(), "right"),
				watch_of(&first()),
				map_of(&first(), "rotated"),
				unmap_of(&first()),
				map_of(&first(), "rotated"),
			]
		);
		assert!(running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_changed_layout_removes_the_old_one_before_it_maps_and_links_the_new_one() {
		let t = Configured::start(timing(10_000, 5000), None);
		assert_eq!(
			configure(&t.share, &first(), "right").await,
			Ok("Z:".to_owned())
		);
		let old_watch = pid_in(&t.path("watch.pid")).await;
		std::fs::remove_file(t.path("watch.pid")).expect("pid removed");
		assert_eq!(
			configure(&t.share, &second(), "right").await,
			Ok("Z:".to_owned())
		);
		assert_eq!(
			t.runs(),
			[
				map_of(&first(), "right"),
				watch_of(&first()),
				remove_of(&first()),
				unmap_of(&first()),
				map_of(&second(), "right"),
				watch_of(&second()),
			]
		);
		assert!(gone(old_watch).await, "the old layout's watch survived");
		assert!(running(pid_in(&t.path("watch.pid")).await));
		assert_eq!(t.kept(), Some(second()));
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_layout_change_is_answered_only_once_the_new_link_is_made() {
		let t = Configured::start(timing(10_000, 5000), None);
		assert_eq!(
			configure(&t.share, &first(), "right").await,
			Ok("Z:".to_owned())
		);
		t.touch_hold();
		let share = t.share.clone();
		let answer = tokio::spawn(async move { configure(&share, &second(), "right").await });
		until_runs(&t.log, 6).await;
		sleep(Duration::from_millis(400)).await;
		assert!(
			!answer.is_finished(),
			"answered before the new link was made"
		);
		std::fs::remove_file(t.path("hold")).expect("release");
		assert_eq!(answer.await.expect("joined"), Ok("Z:".to_owned()));
		t.stop().await;
	}

	impl Configured {
		fn touch_hold(&self) {
			std::fs::write(self.path("hold"), "").expect("hold");
		}
	}

	#[tokio::test]
	async fn an_invalid_layout_or_secret_is_refused_before_anything_runs() {
		let t = Configured::start(timing(100, 5000), None);
		let mut bad = first();
		bad.root = r"C:\Windows\x".to_owned();
		match configure(&t.share, &bad, "right").await {
			Err(GuestError::Invalid(reason)) => assert!(reason.contains("system"), "{reason}"),
			other => panic!("{other:?}"),
		}
		match configure(&t.share, &first(), "").await {
			Err(GuestError::Invalid(reason)) => assert!(reason.contains("secret"), "{reason}"),
			other => panic!("{other:?}"),
		}
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), Vec::<String>::new());
		assert_eq!(t.kept(), None);
		assert!(t.share.secrets().borrow().is_none());
		t.stop().await;
	}

	#[tokio::test]
	async fn a_kept_layout_starts_its_watch_at_once_and_maps_on_the_hosts_secret() {
		let t = Configured::start(timing(100, 5000), Some(first()));
		let watch = pid_in(&t.path("watch.pid")).await;
		sleep(Duration::from_millis(200)).await;
		assert_eq!(
			t.runs(),
			[watch_of(&first())],
			"mapped before the host's secret"
		);
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert_eq!(t.runs(), [watch_of(&first()), map_of(&first(), "right")]);
		assert!(running(watch), "the early watch was stopped");
		assert_eq!(
			configure(&t.share, &first(), "right").await,
			Ok("Z:".to_owned())
		);
		assert_eq!(t.runs().len(), 2, "{:?}", t.runs());
		t.stop().await;
	}

	#[tokio::test]
	async fn an_apply_failure_from_before_the_map_does_not_answer_the_host() {
		let dir_timing = Timing {
			settle: Duration::from_secs(2),
			..timing(100, 5000)
		};
		let t = Configured::start(dir_timing, Some(first()));
		std::fs::write(t.path("applyfail"), "1326").expect("write");
		pid_in(&t.path("watch.pid")).await;
		let share = t.share.clone();
		let answer = tokio::spawn(async move { send(&share, "right").await });
		sleep(Duration::from_millis(800)).await;
		assert!(
			!answer.is_finished(),
			"an apply-failed from before the map answered"
		);
		std::fs::remove_file(t.path("applyfail")).expect("found");
		assert_eq!(answer.await.expect("joined"), Ok("Z:".to_owned()));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_service_with_install_flags_takes_only_their_layout() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let share = ShareState::fixed(Some(first()));
		let task = tokio::spawn(keep_layout(
			first().layout(&guest_script(dir.path(), &log)),
			share.clone(),
			timing(100, 5000),
		));
		match configure(&share, &second(), "right").await {
			Err(GuestError::Invalid(reason)) => {
				assert!(reason.contains("install flags"), "{reason}")
			}
			other => panic!("{other:?}"),
		}
		assert_eq!(
			configure(&share, &first(), "right").await,
			Ok("Z:".to_owned())
		);
		assert_eq!(runs(&log), [map_of(&first(), "right"), watch_of(&first())]);
		task.abort();
		let _ = task.await;
	}

	#[tokio::test]
	async fn a_rejection_reported_while_a_new_password_is_mapped_leaves_it_alone() {
		let t = Running::start(timing(10_000, 5000));
		t.mapped().await;
		t.touch("slow", "0.5");
		let share = t.share.clone();
		let answer = tokio::spawn(async move { send(&share, "rotated").await });
		sleep(Duration::from_millis(200)).await;
		t.touch("lost", "1326");
		assert_eq!(answer.await.expect("joined"), Ok("Z:".to_owned()));
		sleep(Duration::from_millis(600)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, ROTATED, UNMAP, ROTATED]);
		assert_eq!(
			std::fs::read_to_string(t.path("connection"))
				.expect("connected")
				.trim(),
			"rotated"
		);
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_rejection_reported_right_after_a_new_password_is_mapped_leaves_it_alone() {
		let t = Running::start(Timing {
			settle: Duration::from_secs(2),
			..timing(10_000, 5000)
		});
		t.mapped().await;
		sleep(Duration::from_millis(2100)).await;
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		t.touch("lost", "1326");
		sleep(Duration::from_millis(500)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, ROTATED, UNMAP, ROTATED]);
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_lockout_reported_by_the_watch_cancels_and_waits_from_its_first_report() {
		let t = Running::start(timing(100, 5000));
		let watch = t.mapped().await;
		sleep(Duration::from_millis(100)).await;
		let locked = std::time::Instant::now();
		t.touch("lost", "1909");
		until_runs(&t.log, 3).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP]);
		sleep(Duration::from_millis(300).saturating_sub(locked.elapsed())).await;
		t.touch("lost", "1909");
		sleep(Duration::from_millis(150)).await;
		assert_eq!(t.runs().len(), 3, "mapped during the lockout");
		until_runs(&t.log, 4).await;
		let waited = locked.elapsed();
		assert!(
			waited >= Duration::from_millis(550) && waited < Duration::from_millis(850),
			"{waited:?}"
		);
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP, MAPPED]);
		assert!(running(watch), "the watch was stopped");
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_lockout_is_waited_out_before_the_newest_password_is_tried_once() {
		let t = Running::start(timing(100, 5000));
		t.touch("locked", "");
		failed_with(send(&t.share, "right").await, "(1909)");
		let locked = std::time::Instant::now();
		let share = t.share.clone();
		let answer = tokio::spawn(async move { send(&share, "rotated").await });
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), [MAPPED], "tried during the lockout");
		failed_with(answer.await.expect("joined"), "(1909)");
		assert!(
			locked.elapsed() >= Duration::from_millis(550),
			"{:?}",
			locked.elapsed()
		);
		assert_eq!(t.runs(), [MAPPED, ROTATED]);
		let again = std::time::Instant::now();
		std::fs::remove_file(t.path("locked")).expect("found");
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs().len(), 2, "tried again during the lockout");
		until_runs(&t.log, 4).await;
		assert!(
			again.elapsed() >= Duration::from_millis(250),
			"{:?}",
			again.elapsed()
		);
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		assert_eq!(t.runs(), [MAPPED, ROTATED, ROTATED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_new_secret_while_mapped_goes_through_1219_without_stopping_the_watch() {
		let t = Running::start(timing(10_000, 5000));
		let watch = t.mapped().await;
		let replaced = std::time::Instant::now();
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		assert!(replaced.elapsed() < Duration::from_secs(1));
		assert_eq!(t.runs(), [MAPPED, WATCHING, ROTATED, UNMAP, ROTATED]);
		assert!(running(watch), "the watch was stopped");
		assert_eq!(send(&t.share, "rotated").await, Ok("Z:".to_owned()));
		sleep(Duration::from_millis(200)).await;
		assert_eq!(t.runs().len(), 5, "mapped again: {:?}", t.runs());
		t.stop().await;
	}

	#[tokio::test]
	async fn a_restarted_service_maps_over_its_connection_without_cancelling_it() {
		let t = Running::start(timing(10_000, 5000));
		t.mapped().await;
		let t = t.restarted(timing(10_000, 5000)).await;
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		until_runs(&t.log, 4).await;
		sleep(Duration::from_millis(200)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, MAPPED, WATCHING]);
		assert!(t.path("connection").exists());
		t.stop().await;
	}

	#[tokio::test]
	async fn a_wrong_new_password_after_the_cancel_is_not_tried_again_at_once() {
		let t = Running::start(timing(200, 5000));
		let watch = t.mapped().await;
		failed_with(send(&t.share, "wrong").await, "(1326)");
		sleep(Duration::from_millis(800)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, WRONG, UNMAP, WRONG]);
		assert!(running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_watch_that_ends_is_started_again_without_a_map() {
		let t = Running::start(timing(200, 5000));
		let first = t.mapped().await;
		std::fs::remove_file(t.path("watch.pid")).expect("pid removed");
		t.touch("quit", "");
		until_runs(&t.log, 3).await;
		assert!(gone(first).await);
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, WATCHING]);
		assert!(running(pid_in(&t.path("watch.pid")).await));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_watch_that_cannot_make_the_link_leads_to_a_map_with_the_same_password() {
		let t = Running::start(timing(200, 5000));
		t.touch("noapply", "");
		failed_with(send(&t.share, "right").await, "bind link");
		until_runs(&t.log, 4).await;
		let all = t.runs();
		assert_eq!(&all[..4], [MAPPED, WATCHING, MAPPED, WATCHING], "{all:?}");
		std::fs::remove_file(t.path("noapply")).expect("found");
		assert_eq!(send(&t.share, "right").await, Ok("Z:".to_owned()));
		assert!(!t.runs().iter().any(|run| run == UNMAP), "{:?}", t.runs());
		t.stop().await;
	}

	#[tokio::test]
	async fn an_error_keeps_the_watch_even_with_the_backing_gone() {
		let t = Running::start(timing(200, 5000));
		let watch = t.mapped().await;
		std::fs::remove_dir_all(t.path("backing")).expect("backing removed");
		t.touch("break", "");
		sleep(Duration::from_millis(600)).await;
		assert!(!t.path("break").exists(), "the watch never saw the error");
		assert_eq!(t.runs(), [MAPPED, WATCHING]);
		assert!(running(watch));
		t.stop().await;
	}

	#[tokio::test]
	async fn dropping_the_layout_kills_its_watch_at_once() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let share = ShareState::new();
		let mut layout = Box::pin(keep_layout(
			sharing(dir.path(), &log),
			share.clone(),
			timing(100, 5000),
		));
		let watch = tokio::select! {
			() = &mut layout => panic!("the layout ended"),
			watch = async {
				assert_eq!(send(&share, "right").await, Ok("Z:".to_owned()));
				pid_in(&dir.path().join("watch.pid")).await
			} => watch,
		};
		assert!(running(watch));
		drop(layout);
		std::thread::sleep(Duration::from_millis(300));
		assert!(!running(watch), "the watch outlived its layout");
	}

	#[tokio::test]
	async fn map_failures_are_read_with_their_code() {
		let dir = tempfile::tempdir().expect("tempdir");
		let coded = script(
			dir.path(),
			r#"echo '{"code":1219,"failed":"map","message":"in use"}'; echo 'Error: in use' >&2; exit 1"#,
		);
		let failure = finished(
			Path::new("sh"),
			&[coded.into()],
			None,
			"sbx-guestfs map",
			Duration::from_secs(5),
		)
		.await
		.expect_err("failed");
		assert_eq!(failure.code, Some(1219));
		assert!(failure.message.contains("in use"), "{}", failure.message);
		assert_eq!(failure.source, Source::Coded);
		let plain = script(dir.path(), "echo 'Error: no secret' >&2; exit 1");
		let failure = finished(
			Path::new("sh"),
			&[plain.into()],
			None,
			"sbx-guestfs map",
			Duration::from_secs(5),
		)
		.await
		.expect_err("failed");
		assert_eq!(failure.source, Source::Unstructured);
		assert_eq!(failure.code, None);
		assert!(
			failure.message.contains("older than 912fb3f7")
				&& failure.message.contains("no secret"),
			"{}",
			failure.message
		);
	}

	fn linked(agent: &bifrostlink::Rpc<BifConfig>, host: &bifrostlink::Rpc<BifConfig>) {
		let (ar, hw) = tokio::io::duplex(1 << 16);
		let (hr, aw) = tokio::io::duplex(1 << 16);
		agent.replace_direct(host.me(), child_port(ar, aw), Rtt(0));
		host.replace_direct(agent.me(), child_port(hr, hw), Rtt(0));
	}

	#[tokio::test]
	async fn the_host_maps_over_a_link_and_a_relinked_host_gets_the_root_again() {
		let t = Running::start(timing(100, 5000));
		let id = ConnId::generate();
		let agent = bifrostlink::Rpc::<BifConfig>::new(Address::Agent(id));
		Guest(Some(t.share.clone())).register_endpoints(&agent);
		let host = bifrostlink::Rpc::<BifConfig>::new(Address::User);
		let ask = |host: &bifrostlink::Rpc<BifConfig>| {
			let client = GuestClient::<BifConfig>::new(host.remote(Address::Agent(id)));
			async move {
				timeout(
					Duration::from_secs(10),
					client.map_share("right".to_owned()),
				)
				.await
				.expect("in time")
				.expect("linked")
			}
		};
		linked(&agent, &host);
		assert_eq!(ask(&host).await, Ok("Z:".to_owned()));
		until_runs(&t.log, 2).await;
		agent.remove_direct(Address::User);
		host.remove_direct(Address::Agent(id));
		linked(&agent, &host);
		assert_eq!(ask(&host).await, Ok("Z:".to_owned()));
		sleep(Duration::from_millis(200)).await;
		assert_eq!(runs(&t.log), [MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn without_a_share_the_links_are_made_at_once() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let program = script(
			dir.path(),
			&format!("echo \"$*\" >> {}; exec sleep 600", log.display()),
		);
		let layout = Layout {
			program: PathBuf::from("sh"),
			share: None,
			watch: vec![program.into(), "watch".into(), "--apply".into()],
			remove: Vec::new(),
			backing: None,
		};
		let task = tokio::spawn(keep_layout(layout, ShareState::new(), TIMING));
		until_runs(&log, 1).await;
		task.abort();
		let _ = task.await;
		assert_eq!(runs(&log), ["watch --apply"]);
	}
}
