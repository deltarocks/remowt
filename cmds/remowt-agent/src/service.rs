#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{debug, info, warn};

use crate::guestfs::{self, Event, GuestLayout, Held, ShareSpec, Stops, bounded, os_code};
use crate::share::{Secret, ShareState};
use crate::share_layout::{Backing, LayoutStore, ShareLayout};
use crate::share_watch::{ShareWatch, ShareWatcher, os_watcher};

pub(crate) const RESTART: Duration = Duration::from_secs(10);
pub(crate) const MAP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const LOCKOUT: Duration = Duration::from_secs(62);
pub(crate) const REJECTED_RETRY: Duration = Duration::from_secs(65);
pub(crate) const FAILURE_CACHE: Duration = Duration::from_secs(30);
pub(crate) const APPLY_LIMIT: Duration = Duration::from_secs(90);
const SMB_PORT: u16 = 445;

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
		requires = "layout_backing",
		help = "Keep this share layout's bind links; without it the service keeps the layout the host sends with configure_share, kept for the next start"
	)]
	pub layout_root: Option<PathBuf>,
	#[arg(long, requires = "layout_root")]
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
pub(crate) struct ShareTarget {
	pub server: String,
	pub share: String,
	pub port: Option<u16>,
	pub user: String,
}

impl ShareTarget {
	fn spec(&self, secret: String) -> ShareSpec {
		ShareSpec {
			server: self.server.clone(),
			share: self.share.clone(),
			port: self.port.unwrap_or(SMB_PORT),
			user: self.user.clone(),
			secret,
			mount: None,
		}
	}
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Layout {
	pub root: PathBuf,
	pub backing: PathBuf,
	pub owned: Vec<String>,
	pub share: Option<ShareTarget>,
}

impl Layout {
	fn guest(&self) -> GuestLayout {
		GuestLayout {
			root: self.root.clone(),
			backing: self.backing.clone(),
			owned: self.owned.clone(),
			local: None,
		}
	}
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
		let share = match &self.share_server {
			Some(server) => Some(ShareTarget {
				server: server.clone(),
				share: self.share_name.clone()?,
				port: self.share_port,
				user: self.share_user.clone()?,
			}),
			None => None,
		};
		Some(Layout {
			root: self.layout_root.clone()?,
			backing: self.layout_backing.clone()?,
			owned: self.layout_owned.clone(),
			share,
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

fn log_event(event: &Event) {
	match event {
		Event::Applied { api, kept: true } => {
			info!(api = %api, "the layout watch kept the bind links in place")
		}
		Event::Applied { api, .. } => info!(api = %api, "the layout watch made the bind links"),
		Event::ApplyFailed { code, message } => warn!(
			?code,
			message = %message,
			"the layout watch could not apply the layout"
		),
		Event::Changed { kind, paths } => {
			debug!(kind = %kind, ?paths, "an owned directory changed")
		}
		Event::Remade { dir } => warn!(
			dir = %dir.display(),
			"the layout watch made an owned directory again; changes made meanwhile were not reported"
		),
		Event::Error { message } => {
			warn!(message = %message, "the layout watch reported an error")
		}
		Event::ShareLost {
			backing,
			code,
			message,
			started_ms,
		} => warn!(
			backing = %backing.display(),
			?code,
			started_ms,
			message = %message,
			"the layout watch reports the share lost"
		),
	}
}

const CONNECTED_WITH_ANOTHER_PASSWORD: i64 = 1219;
const INVALID_PASSWORD: i64 = 86;
const LOGON_FAILURE: i64 = 1326;
const LOCKED_OUT: i64 = 1909;

#[derive(Debug, Clone, PartialEq)]
struct Failure {
	code: Option<i64>,
	message: String,
}

async fn called<T: Send + 'static>(
	what: &'static str,
	bound: Duration,
	call: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Failure> {
	match bounded(what, bound, call).await {
		Ok(Ok(value)) => Ok(value),
		Ok(Err(error)) => {
			let code = os_code(&error);
			Err(Failure {
				code,
				message: format!(
					"{what} failed ({}): {error:#}",
					code.map_or_else(|| "no code".to_owned(), |code| code.to_string())
				),
			})
		}
		Err(_) => Err(Failure {
			code: None,
			message: format!(
				"{what} did not finish within {bound:?}; the service stopped waiting and left it to end on its own"
			),
		}),
	}
}

async fn cancelled(target: &ShareTarget, bound: Duration) {
	let spec = target.spec(String::new());
	match called("unmap", bound, move || guestfs::unmap(&spec)).await {
		Ok(()) => info!("cancelled the share's connection"),
		Err(e) => warn!("cancelling the share's connection failed: {}", e.message),
	}
}

#[derive(Clone)]
struct InFlight(Arc<watch::Sender<HashMap<String, usize>>>);

struct Flying {
	flight: InFlight,
	secret: String,
}

impl InFlight {
	fn new() -> Self {
		Self(Arc::new(watch::channel(HashMap::new()).0))
	}

	fn start(&self, secret: &str) -> Flying {
		self.0
			.send_modify(|running| *running.entry(secret.to_owned()).or_default() += 1);
		Flying {
			flight: self.clone(),
			secret: secret.to_owned(),
		}
	}

	fn running(&self, secret: &str) -> bool {
		self.0.borrow().contains_key(secret)
	}

	fn subscribe(&self) -> watch::Receiver<HashMap<String, usize>> {
		self.0.subscribe()
	}
}

impl Drop for Flying {
	fn drop(&mut self) {
		self.flight.0.send_modify(|running| {
			if let Some(count) = running.get_mut(&self.secret) {
				*count -= 1;
				if *count == 0 {
					running.remove(&self.secret);
				}
			}
		});
	}
}

async fn mapped(
	target: &ShareTarget,
	secret: &str,
	bound: Duration,
	flights: &InFlight,
) -> Result<String, Failure> {
	let map = || {
		info!("starting a map of the share");
		let spec = target.spec(secret.to_owned());
		let flying = flights.start(secret);
		called("map", bound, move || {
			let _flying = flying;
			guestfs::map(&spec)
		})
	};
	let root = match map().await {
		Err(e) if e.code == Some(CONNECTED_WITH_ANOTHER_PASSWORD) => {
			info!(
				"the share is connected with another password, cancelling that connection: {}",
				e.message
			);
			cancelled(target, bound).await;
			map().await?
		}
		outcome => outcome?,
	};
	Ok(root.display().to_string())
}

enum WatchEvent {
	Applied,
	ApplyFailed { code: Option<i64>, message: String },
	ShareLost { code: Option<i64>, started_ms: u64 },
	Ended { applied: bool },
}

async fn watched(
	layout: &Layout,
	timing: Timing,
	events: &mpsc::UnboundedSender<WatchEvent>,
	remaps: &mut watch::Receiver<()>,
	stops: &Stops,
) -> bool {
	let (sender, receiver) = std::sync::mpsc::channel();
	let started = {
		let guest = layout.guest();
		called("starting the layout watch", timing.map_timeout, move || {
			guestfs::watch(guest, sender)
		})
		.await
	};
	let held = match started {
		Ok(watch) => Held::new(watch, stops.clone()),
		Err(e) => {
			warn!("{}", e.message);
			return false;
		}
	};
	let (forward, mut received) = mpsc::unbounded_channel();
	let forwarding = std::thread::Builder::new()
		.name("guestfs watch events".to_owned())
		.spawn(move || {
			for event in receiver {
				if forward.send(event).is_err() {
					return;
				}
			}
		});
	if let Err(e) = forwarding {
		warn!("starting the layout watch's event thread failed: {e}");
		return false;
	}
	let mut applied = false;
	loop {
		tokio::select! {
			event = received.recv() => {
				let Some(event) = event else {
					break;
				};
				log_event(&event);
				let event = match event {
					Event::Applied { .. } => {
						applied = true;
						WatchEvent::Applied
					}
					Event::ApplyFailed { code, message } => WatchEvent::ApplyFailed {
						code: code.map(i64::from),
						message,
					},
					Event::ShareLost { code, started_ms, .. } => WatchEvent::ShareLost {
						code: code.map(i64::from),
						started_ms,
					},
					_ => continue,
				};
				let _ = events.send(event);
			}
			Ok(()) = remaps.changed() => held.remapped(),
		}
	}
	warn!("the layout watch ended");
	applied
}

async fn keep_watching(
	layout: Layout,
	timing: Timing,
	events: mpsc::UnboundedSender<WatchEvent>,
	mut remaps: watch::Receiver<()>,
	stops: Stops,
) {
	loop {
		let applied = watched(&layout, timing, &events, &mut remaps, &stops).await;
		if events.send(WatchEvent::Ended { applied }).is_err() {
			return;
		}
		sleep(timing.restart).await;
	}
}

enum Credential {
	Rejected,
	LockedOut,
	Other,
}

fn credential(code: Option<i64>) -> Credential {
	match code {
		Some(INVALID_PASSWORD | LOGON_FAILURE) => Credential::Rejected,
		Some(LOCKED_OUT) => Credential::LockedOut,
		_ => Credential::Other,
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
	flights: InFlight,
	held: u64,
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
			flights: InFlight::new(),
			held: 0,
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
		if self.flights.running(&latest.value) {
			if latest.generation > self.held {
				self.held = latest.generation;
				info!(
					"a map with this password the service stopped waiting for still runs; it is tried again once that call returns"
				);
				self.share.failed(
					latest.generation,
					"a map with this password from before still runs; it is tried again once that call returns".to_owned(),
				);
			}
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

	fn start(&mut self, target: &ShareTarget) -> (Option<String>, Operation) {
		let target = target.clone();
		let bound = self.timing.map_timeout;
		if std::mem::take(&mut self.cancel) {
			return (
				None,
				Box::pin(async move {
					cancelled(&target, bound).await;
					Done::Cancelled
				}),
			);
		}
		self.resend = None;
		self.locked_until = None;
		let secret = self.latest.clone().expect("a secret to map");
		let flights = self.flights.clone();
		(
			Some(secret.value.clone()),
			Box::pin(async move {
				let outcome = mapped(&target, &secret.value, bound, &flights).await;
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
				if self.flights.running(&secret.value) {
					self.held = self.held.max(generation);
				}
				if self
					.mapped
					.as_ref()
					.is_some_and(|(mapped, _)| mapped.value != secret.value)
				{
					self.mapped = None;
					self.lost = false;
				}
				match credential(failure.code) {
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
				let stale = self.mapped_ms.is_some_and(|mapped| started_ms < mapped);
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
					Credential::Other => {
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
	keep_layout_while(layout, share, timing, os_watcher(), Kept::default()).await;
}

#[derive(Default)]
struct Kept {
	layout: Option<Arc<ShareLayout>>,
	early: bool,
	stop: Option<watch::Receiver<bool>>,
	stops: Stops,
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

async fn watch_only(layout: Layout, timing: Timing) {
	let (events, mut drained) = mpsc::unbounded_channel();
	let (_remaps, remapped) = watch::channel(());
	let watching = keep_watching(layout, timing, events, remapped, Stops::default());
	tokio::pin!(watching);
	loop {
		tokio::select! {
			() = &mut watching => return,
			Some(_) = drained.recv() => {}
		}
	}
}

async fn keep_layout_while(
	layout: Layout,
	share: Arc<ShareState>,
	timing: Timing,
	watcher: ShareWatcher,
	mut kept: Kept,
) {
	let Some(target) = layout.share.clone() else {
		return watch_only(layout, timing).await;
	};
	info!("waiting for the host to send the share's secret");
	let mut secrets = share.secrets();
	let (events, mut watch_events) = mpsc::unbounded_channel();
	let (remaps, _) = watch::channel(());
	let mut keeper = Keeper::new(share, timing);
	let mut flights = keeper.flights.subscribe();
	let initial = secrets.borrow_and_update().clone();
	if !kept.foreign(initial.as_ref()) {
		keeper.secret(initial);
	}
	let mut watching: Option<Pin<Box<dyn Future<Output = ()> + Send>>> = None;
	if kept.early {
		info!(
			"starting the layout watch with the kept layout, so its root refuses local writes before the host maps the share"
		);
		watching = Some(Box::pin(keep_watching(
			layout.clone(),
			timing,
			events.clone(),
			remaps.subscribe(),
			kept.stops.clone(),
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
			Ok(()) = flights.changed() => {}
			done = async { running.as_mut().expect("an operation runs").1.as_mut().await }, if running.is_some() => {
				running = None;
				if keeper.done(done) {
					remaps.send_replace(());
					share_watch = Some(ShareWatch::open(
						layout.backing.clone(),
						timing.restart,
						watcher.clone(),
					));
					if watching.is_none() {
						watching = Some(Box::pin(keep_watching(
							layout.clone(),
							timing,
							events.clone(),
							remaps.subscribe(),
							kept.stops.clone(),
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
				running = Some(keeper.start(&target));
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

async fn torn_down(old: &ShareLayout, timing: Timing, stops: &Stops) {
	stops.waited().await;
	let layout = old.layout();
	let removed = {
		let guest = layout.guest();
		called("removing the layout", timing.map_timeout, move || {
			guestfs::remove(&guest)
		})
		.await
	};
	match removed {
		Ok(removed) => info!(root = %old.root, removed, "removed the old layout's links"),
		Err(e) => warn!(root = %old.root, "removing the old layout's links failed: {}", e.message),
	}
	if let Some(target) = &layout.share {
		cancelled(target, timing.map_timeout).await;
	}
}

pub(crate) async fn keep_share(
	kept: Option<ShareLayout>,
	share: Arc<ShareState>,
	store: Option<LayoutStore>,
	timing: Timing,
	watcher: ShareWatcher,
) {
	let mut secrets = share.secrets();
	let stops = Stops::default();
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
				torn_down(&old, timing, &stops).await;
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
			layout.layout(),
			share.clone(),
			timing,
			watcher.clone(),
			Kept {
				layout: Some(layout.clone()),
				early,
				stop: Some(stopping),
				stops: stops.clone(),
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use clap::Parser;

	use super::*;

	#[derive(Parser)]
	struct Cli {
		#[command(flatten)]
		args: ServiceArgs,
	}

	fn parse(args: &[&str]) -> Result<ServiceArgs, clap::Error> {
		Cli::try_parse_from(std::iter::once("service").chain(args.iter().copied())).map(|c| c.args)
	}

	#[test]
	fn the_arguments_survive_the_service_command_line() {
		let args = parse(&[
			"--serial",
			"org.remowt.agent",
			"--log",
			r"C:\Windows\Temp\remowt agent.log",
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
		assert_eq!(
			layout,
			Layout {
				root: PathBuf::from(r"D:\ws\project"),
				backing: PathBuf::from("-backing"),
				owned: vec!["target".to_owned(), "a,b".to_owned()],
				share: Some(ShareTarget {
					server: "10.0.2.2".to_owned(),
					share: "ws".to_owned(),
					port: Some(4450),
					user: "vm".to_owned(),
				}),
			}
		);
		assert_eq!(parse(&["--pipe", "remowt"]).expect("parsed").layout(), None);
	}

	#[test]
	fn a_service_may_have_no_layout() {
		let args = parse(&[
			"--serial",
			"org.remowt.agent",
			"--log",
			r"C:\Windows\Temp\remowt-service.log",
		])
		.expect("parsed");
		assert_eq!(args.layout(), None);
		assert_eq!(args.share_layout(), None);
		let again =
			Cli::try_parse_from(std::iter::once(OsString::from("service")).chain(args.to_args()))
				.expect("parsed again")
				.args;
		assert_eq!(again, args);
		assert!(parse(&["--pipe", "p", "--layout-owned", "target"]).is_err());
		assert!(
			parse(&[
				"--pipe",
				"p",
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
		assert_eq!(layout.layout(), args.layout().expect("layout"));
	}

	#[test]
	fn the_arguments_need_one_transport_and_a_whole_layout() {
		let layout = ["--layout-root", "r", "--layout-backing", "b"];
		let with = |extra: &[&'static str]| {
			let mut args = vec!["--pipe", "p"];
			args.extend(layout);
			args.extend(extra);
			parse(&args)
		};
		assert!(parse(&[]).is_err());
		assert!(parse(&["--serial", "a", "--pipe", "b"]).is_err());
		assert!(parse(&["--pipe", "b", "--layout-root", "r", "--layout-backing", "b"]).is_ok());
		assert!(parse(&["--pipe", "b", "--layout-root", "r"]).is_err());
		assert!(parse(&["--pipe", "b", "--layout-backing", "b"]).is_err());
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

	#[tokio::test]
	async fn failures_carry_their_os_code_and_a_late_call_is_told_apart() {
		let failure = called("map", Duration::from_secs(5), || -> anyhow::Result<()> {
			Err(anyhow::Error::new(std::io::Error::from_raw_os_error(1219)).context("failed"))
		})
		.await
		.expect_err("failed");
		assert_eq!(failure.code, Some(1219));
		assert!(
			failure.message.starts_with("map failed (1219): "),
			"{}",
			failure.message
		);
		let failure = called("unmap", Duration::from_secs(5), || -> anyhow::Result<()> {
			Err(anyhow::anyhow!("no connection"))
		})
		.await
		.expect_err("failed");
		assert_eq!(failure.code, None);
		assert_eq!(failure.message, "unmap failed (no code): no connection");
		let failure = called(
			"map",
			Duration::from_millis(100),
			|| -> anyhow::Result<()> {
				std::thread::sleep(Duration::from_millis(500));
				Ok(())
			},
		)
		.await
		.expect_err("late");
		assert_eq!(failure.code, None);
		assert!(
			failure.message.contains("did not finish within 100ms"),
			"{}",
			failure.message
		);
	}
}
