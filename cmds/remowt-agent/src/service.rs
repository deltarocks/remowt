use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use std::sync::Arc;
use tokio::sync::{mpsc, watch};

use crate::guestfs::{Event, GuestLayout, Guestfs, Held, ShareSpec, Stops, bounded, os_code};
use crate::share::{Secret, ShareState};
use crate::share_layout::{Backing, LayoutStore, ShareLayout};
use crate::share_watch::{ShareWatch, ShareWatcher, os_watcher};
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{debug, info, warn};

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

async fn cancelled(guestfs: &Arc<dyn Guestfs>, target: &ShareTarget, bound: Duration) {
	let guestfs = guestfs.clone();
	let spec = target.spec(String::new());
	match called("unmap", bound, move || guestfs.unmap(&spec)).await {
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
	guestfs: &Arc<dyn Guestfs>,
	target: &ShareTarget,
	secret: &str,
	bound: Duration,
	flights: &InFlight,
) -> Result<String, Failure> {
	let map = || {
		info!("starting a map of the share");
		let guestfs = guestfs.clone();
		let spec = target.spec(secret.to_owned());
		let flying = flights.start(secret);
		called("map", bound, move || {
			let _flying = flying;
			guestfs.map(&spec)
		})
	};
	let root = match map().await {
		Err(e) if e.code == Some(CONNECTED_WITH_ANOTHER_PASSWORD) => {
			info!(
				"the share is connected with another password, cancelling that connection: {}",
				e.message
			);
			cancelled(guestfs, target, bound).await;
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
	guestfs: &Arc<dyn Guestfs>,
	layout: &Layout,
	timing: Timing,
	events: &mpsc::UnboundedSender<WatchEvent>,
	remaps: &mut watch::Receiver<()>,
	stops: &Stops,
) -> bool {
	let (sender, receiver) = std::sync::mpsc::channel();
	let started = {
		let guestfs = guestfs.clone();
		let guest = layout.guest();
		called("starting the layout watch", timing.map_timeout, move || {
			guestfs.watch(guest, sender)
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
	guestfs: Arc<dyn Guestfs>,
	layout: Layout,
	timing: Timing,
	events: mpsc::UnboundedSender<WatchEvent>,
	mut remaps: watch::Receiver<()>,
	stops: Stops,
) {
	loop {
		let applied = watched(&guestfs, &layout, timing, &events, &mut remaps, &stops).await;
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

	fn start(
		&mut self,
		guestfs: &Arc<dyn Guestfs>,
		target: &ShareTarget,
	) -> (Option<String>, Operation) {
		let guestfs = guestfs.clone();
		let target = target.clone();
		let bound = self.timing.map_timeout;
		if std::mem::take(&mut self.cancel) {
			return (
				None,
				Box::pin(async move {
					cancelled(&guestfs, &target, bound).await;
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
				let outcome = mapped(&guestfs, &target, &secret.value, bound, &flights).await;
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

pub(crate) async fn keep_layout(
	guestfs: Arc<dyn Guestfs>,
	layout: Layout,
	share: Arc<ShareState>,
	timing: Timing,
) {
	keep_layout_watching(guestfs, layout, share, timing, os_watcher()).await;
}

pub(crate) async fn keep_layout_watching(
	guestfs: Arc<dyn Guestfs>,
	layout: Layout,
	share: Arc<ShareState>,
	timing: Timing,
	watcher: ShareWatcher,
) {
	keep_layout_while(guestfs, layout, share, timing, watcher, Kept::default()).await;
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

async fn watch_only(guestfs: Arc<dyn Guestfs>, layout: Layout, timing: Timing) {
	let (events, mut drained) = mpsc::unbounded_channel();
	let (_remaps, remapped) = watch::channel(());
	let watching = keep_watching(guestfs, layout, timing, events, remapped, Stops::default());
	tokio::pin!(watching);
	loop {
		tokio::select! {
			() = &mut watching => return,
			Some(_) = drained.recv() => {}
		}
	}
}

async fn keep_layout_while(
	guestfs: Arc<dyn Guestfs>,
	layout: Layout,
	share: Arc<ShareState>,
	timing: Timing,
	watcher: ShareWatcher,
	mut kept: Kept,
) {
	let Some(target) = layout.share.clone() else {
		return watch_only(guestfs, layout, timing).await;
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
			guestfs.clone(),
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
							guestfs.clone(),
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
				running = Some(keeper.start(&guestfs, &target));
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

async fn torn_down(guestfs: &Arc<dyn Guestfs>, old: &ShareLayout, timing: Timing, stops: &Stops) {
	stops.waited().await;
	let layout = old.layout();
	let removed = {
		let guestfs = guestfs.clone();
		let guest = layout.guest();
		called("removing the layout", timing.map_timeout, move || {
			guestfs.remove(&guest)
		})
		.await
	};
	match removed {
		Ok(removed) => info!(root = %old.root, removed, "removed the old layout's links"),
		Err(e) => warn!(root = %old.root, "removing the old layout's links failed: {}", e.message),
	}
	if let Some(target) = &layout.share {
		cancelled(guestfs, target, timing.map_timeout).await;
	}
}

pub(crate) async fn keep_share(
	guestfs: Arc<dyn Guestfs>,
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
				torn_down(&guestfs, &old, timing, &stops).await;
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
			guestfs.clone(),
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
	use bifrostlink::Rtt;
	use clap::Parser;
	use remowt_link_shared::generated::remowt::guest::service::Error as GuestError;
	use remowt_link_shared::generated::remowt::guest::service::{
		Client as GuestClient, Server as _,
	};
	use remowt_link_shared::generated::remowt::guest::{InvalidLayout, MapFailed};
	use remowt_link_shared::port::child_port;
	use remowt_link_shared::{Address, BifConfig, ConnId};
	use tokio::time::timeout;

	use super::*;
	use crate::guestfs::Watching;
	use crate::share::Guest;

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

	struct FakeState {
		dir: PathBuf,
		log: PathBuf,
		watches: std::sync::Mutex<Vec<(u32, bool)>>,
		hanging: std::sync::atomic::AtomicUsize,
	}

	#[derive(Clone)]
	struct Fake(Arc<FakeState>);

	fn fake_failure(code: i32) -> anyhow::Error {
		anyhow::Error::new(std::io::Error::from_raw_os_error(code)).context("the fake failed")
	}

	impl Fake {
		fn new(dir: &Path, log: &Path) -> Self {
			Self(Arc::new(FakeState {
				dir: dir.to_owned(),
				log: log.to_owned(),
				watches: std::sync::Mutex::new(Vec::new()),
				hanging: std::sync::atomic::AtomicUsize::new(0),
			}))
		}

		fn guestfs(&self) -> Arc<dyn Guestfs> {
			Arc::new(self.clone())
		}

		fn path(&self, name: &str) -> PathBuf {
			self.0.dir.join(name)
		}

		fn exists(&self, name: &str) -> bool {
			self.path(name).exists()
		}

		fn read(&self, name: &str) -> Option<String> {
			std::fs::read_to_string(self.path(name))
				.ok()
				.map(|text| text.trim().to_owned())
		}

		fn append(&self, path: &Path, line: &str) {
			use std::io::Write as _;
			let mut file = std::fs::OpenOptions::new()
				.create(true)
				.append(true)
				.open(path)
				.expect("append");
			writeln!(file, "{line}").expect("appended");
		}

		fn note(&self, line: &str, secret: &str) {
			self.append(&self.0.log, &format!("{line} secret={secret}"));
		}

		fn shown(&self, path: &Path) -> String {
			let text = path.display().to_string();
			let dir = self.0.dir.display().to_string();
			match text.strip_prefix(&dir) {
				Some(rest) => format!("$DIR{rest}"),
				None => text,
			}
		}

		fn share_args(spec: &ShareSpec) -> String {
			let port = if spec.port == SMB_PORT {
				String::new()
			} else {
				format!(" --port={}", spec.port)
			};
			format!(
				"--server={} --share={}{port} --user={}",
				spec.server, spec.share, spec.user
			)
		}

		fn layout_args(&self, layout: &GuestLayout) -> String {
			let mut args = format!(
				"--root={} --backing={}",
				self.shown(&layout.root),
				self.shown(&layout.backing)
			);
			for owned in &layout.owned {
				args.push_str(&format!(" --owned={owned}"));
			}
			args
		}

		fn running(&self, id: u32) -> bool {
			self.0
				.watches
				.lock()
				.expect("watches")
				.iter()
				.any(|&(watch, alive)| watch == id && alive)
		}

		fn latest(&self) -> Option<u32> {
			self.0
				.watches
				.lock()
				.expect("watches")
				.iter()
				.filter(|(_, alive)| *alive)
				.map(|(id, _)| *id)
				.max()
		}

		async fn watch(&self) -> u32 {
			timeout(Duration::from_secs(10), async {
				loop {
					if let Some(id) = self.latest() {
						return id;
					}
					sleep(Duration::from_millis(20)).await;
				}
			})
			.await
			.expect("a watch runs")
		}

		async fn newer(&self, than: u32) -> u32 {
			timeout(Duration::from_secs(10), async {
				loop {
					if let Some(id) = self.latest().filter(|id| *id > than) {
						return id;
					}
					sleep(Duration::from_millis(20)).await;
				}
			})
			.await
			.expect("a newer watch runs")
		}

		async fn gone(&self, id: u32) -> bool {
			timeout(Duration::from_secs(10), async {
				while self.running(id) {
					sleep(Duration::from_millis(20)).await;
				}
			})
			.await
			.is_ok()
		}

		fn hanging(&self) -> usize {
			self.0.hanging.load(std::sync::atomic::Ordering::SeqCst)
		}

		async fn until_hanging(&self, count: usize) {
			timeout(Duration::from_secs(10), async {
				while self.hanging() != count {
					sleep(Duration::from_millis(20)).await;
				}
			})
			.await
			.expect("the hanging maps changed");
		}

		fn lost(code: &str, started: Option<&str>) -> Event {
			Event::ShareLost {
				backing: PathBuf::from("b"),
				code: Some(code.parse().expect("a code")),
				message: "lost".to_owned(),
				started_ms: started.map_or_else(now_ms, |s| s.parse().expect("a time")),
			}
		}

		fn keep_watching(&self, events: std::sync::mpsc::Sender<Event>, stop: &AtomicBool) {
			let stopped = || stop.load(std::sync::atomic::Ordering::SeqCst);
			let pause = |ms| std::thread::sleep(Duration::from_millis(ms));
			while self.exists("hold") {
				if stopped() {
					return;
				}
				pause(50);
			}
			if self.exists("noapply") {
				return;
			}
			while let Some(code) = self.read("applyfail") {
				if stopped() {
					return;
				}
				let failed = Event::ApplyFailed {
					code: code.parse().ok(),
					message: "applying failed".to_owned(),
				};
				if events.send(failed).is_err() {
					return;
				}
				pause(100);
			}
			let applied = Event::Applied {
				api: "Fake".to_owned(),
				kept: false,
			};
			if events.send(applied).is_err() {
				return;
			}
			while !stopped() {
				let mut sent = Vec::new();
				if self.exists("break") {
					let _ = std::fs::remove_file(self.path("break"));
					sent.push(Event::Error {
						message: "access denied".to_owned(),
					});
				}
				if !self.exists("backoff")
					&& let Some(line) = self.read("failing")
				{
					let _ = std::fs::remove_file(self.path("failing"));
					std::fs::write(self.path("backoff"), "").expect("backoff");
					let mut words = line.split_whitespace();
					sent.push(Self::lost(words.next().expect("a code"), words.next()));
				}
				if let Some(line) = self.read("lost") {
					let _ = std::fs::remove_file(self.path("lost"));
					let mut words = line.split_whitespace();
					sent.push(Self::lost(words.next().expect("a code"), words.next()));
				}
				if let Some(code) = self.read("losing") {
					sent.push(Self::lost(&code, None));
				}
				for event in sent {
					if events.send(event).is_err() {
						return;
					}
				}
				if self.exists("quit") {
					let _ = std::fs::remove_file(self.path("quit"));
					return;
				}
				pause(50);
			}
		}
	}

	use std::sync::atomic::AtomicBool;

	struct FakeWatch {
		fake: Fake,
		stop: Arc<AtomicBool>,
		thread: Option<std::thread::JoinHandle<()>>,
	}

	impl Watching for FakeWatch {
		fn remapped(&self) {
			let _ = std::fs::remove_file(self.fake.path("backoff"));
			self.fake.append(&self.fake.path("remaps"), "mapped");
		}
	}

	impl Drop for FakeWatch {
		fn drop(&mut self) {
			self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
			if let Some(thread) = self.thread.take() {
				let _ = thread.join();
			}
		}
	}

	impl Guestfs for Fake {
		fn map(&self, share: &ShareSpec) -> anyhow::Result<PathBuf> {
			self.note(&format!("map {}", Self::share_args(share)), &share.secret);
			if share.secret == "hang" {
				self.0
					.hanging
					.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				let until = std::time::Instant::now() + Duration::from_secs(60);
				while !self.exists("release") && std::time::Instant::now() < until {
					std::thread::sleep(Duration::from_millis(20));
				}
				self.0
					.hanging
					.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
			}
			if let Some(seconds) = self.read("slow") {
				std::thread::sleep(Duration::from_secs_f64(seconds.parse().expect("seconds")));
			}
			if self.exists("locked") {
				return Err(fake_failure(1909));
			}
			match self.read("connection") {
				Some(connected) if connected != share.secret => return Err(fake_failure(1219)),
				Some(_) => {}
				None => {
					let server = self
						.read("server")
						.unwrap_or_else(|| "right rotated".to_owned());
					if !server.split_whitespace().any(|word| word == share.secret) {
						return Err(fake_failure(1326));
					}
					std::fs::write(self.path("connection"), &share.secret).expect("connection");
				}
			}
			std::fs::create_dir_all(self.path("backing")).expect("backing");
			Ok(PathBuf::from("Z:"))
		}

		fn unmap(&self, share: &ShareSpec) -> anyhow::Result<()> {
			self.note(&format!("unmap {}", Self::share_args(share)), &share.secret);
			if !self.exists("connection") {
				return Err(fake_failure(2250));
			}
			std::fs::remove_file(self.path("connection")).expect("unmapped");
			Ok(())
		}

		fn remove(&self, layout: &GuestLayout) -> anyhow::Result<bool> {
			self.note(&format!("remove {}", self.layout_args(layout)), "");
			Ok(true)
		}

		fn watch(
			&self,
			layout: GuestLayout,
			events: std::sync::mpsc::Sender<Event>,
		) -> anyhow::Result<Box<dyn Watching>> {
			self.note(&format!("watch --apply {}", self.layout_args(&layout)), "");
			let id = {
				let mut watches = self.0.watches.lock().expect("watches");
				let id = watches.len() as u32 + 1;
				watches.push((id, true));
				id
			};
			let stop = Arc::new(AtomicBool::new(false));
			let fake = self.clone();
			let stopping = stop.clone();
			let thread = std::thread::spawn(move || {
				fake.keep_watching(events, &stopping);
				if fake.exists("note-ends") {
					fake.note("watch ended", "");
				}
				for watch in fake.0.watches.lock().expect("watches").iter_mut() {
					if watch.0 == id {
						watch.1 = false;
					}
				}
			});
			Ok(Box::new(FakeWatch {
				fake: self.clone(),
				stop,
				thread: Some(thread),
			}))
		}
	}

	fn sharing(dir: &Path) -> Layout {
		Layout {
			root: dir.join("root"),
			backing: dir.join("backing"),
			owned: Vec::new(),
			share: Some(ShareTarget {
				server: "s".to_owned(),
				share: "ws".to_owned(),
				port: None,
				user: "u".to_owned(),
			}),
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

	const UNMAP: &str = "unmap --server=s --share=ws --user=u secret=";
	const MAPPED: &str = "map --server=s --share=ws --user=u secret=right";
	const ROTATED: &str = "map --server=s --share=ws --user=u secret=rotated";
	const WRONG: &str = "map --server=s --share=ws --user=u secret=wrong";
	const WATCHING: &str = "watch --apply --root=$DIR/root --backing=$DIR/backing secret=";

	async fn send(share: &Arc<ShareState>, secret: &str) -> Result<String, GuestError> {
		timeout(
			Duration::from_secs(10),
			Guest(Some(share.clone())).map_share(Address::User, secret.to_owned()),
		)
		.await
		.expect("answered in time")
	}

	fn failed_with(answer: Result<String, GuestError>, needle: &str) {
		match answer {
			Err(GuestError::MapFailed(MapFailed { message })) => {
				assert!(message.contains(needle), "{message}")
			}
			other => panic!("{other:?}"),
		}
	}

	struct Running {
		dir: tempfile::TempDir,
		log: PathBuf,
		fake: Fake,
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
			let fake = Fake::new(dir.path(), &log);
			let share = ShareState::new();
			let task = tokio::spawn(keep_layout_watching(
				fake.guestfs(),
				sharing(dir.path()),
				share.clone(),
				timing,
				watcher,
			));
			Self {
				dir,
				log,
				fake,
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
			assert_eq!(
				send(&self.share, "right").await.expect("answered"),
				"Z:".to_owned()
			);
			until_runs(&self.log, 2).await;
			self.fake.watch().await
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
				self.fake.guestfs(),
				sharing(self.dir.path()),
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
	async fn the_secret_reaches_only_the_map_and_the_links_follow_the_map() {
		let t = Running::start(timing(100, 5000));
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), Vec::<String>::new(), "ran before the secret came");
		t.mapped().await;
		assert_eq!(t.runs(), [MAPPED, WATCHING]);
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert_eq!(answer.await.expect("joined").expect("answered"), "Z:");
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
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		assert!(t.fake.running(watch), "the watch was stopped");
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
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert!(t.fake.running(watch), "the watch was stopped");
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
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(t.runs(), [MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_hung_map_is_answered_after_its_bound_and_left_to_end() {
		let t = Running::start(timing(10_000, 300));
		let started = std::time::Instant::now();
		failed_with(send(&t.share, "hang").await, "did not finish");
		assert!(
			started.elapsed() < Duration::from_secs(2),
			"{:?}",
			started.elapsed()
		);
		assert_eq!(t.fake.hanging(), 1, "the hung map was not left to end");
		t.touch("release", "");
		t.fake.until_hanging(0).await;
		t.stop().await;
	}

	#[tokio::test]
	async fn a_server_that_never_answers_holds_one_map_per_password_and_a_new_password_maps_at_once()
	 {
		const HUNG: &str = "map --server=s --share=ws --user=u secret=hang";
		let t = Running::start(timing(100, 300));
		failed_with(send(&t.share, "hang").await, "did not finish");
		sleep(Duration::from_millis(1500)).await;
		assert_eq!(t.fake.hanging(), 1, "{:?}", t.runs());
		assert_eq!(t.runs(), [HUNG], "tried again while its map hung");
		let resent = std::time::Instant::now();
		failed_with(send(&t.share, "hang").await, "still runs");
		assert!(
			resent.elapsed() < Duration::from_millis(200),
			"{:?}",
			resent.elapsed()
		);
		sleep(Duration::from_millis(500)).await;
		assert_eq!(t.fake.hanging(), 1, "{:?}", t.runs());
		let started = std::time::Instant::now();
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		assert!(
			started.elapsed() < Duration::from_secs(1),
			"{:?}",
			started.elapsed()
		);
		assert_eq!(t.fake.hanging(), 1);
		t.touch("release", "");
		t.fake.until_hanging(0).await;
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), [HUNG, MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_new_secret_replaces_a_hung_map_at_once() {
		let t = Running::start(timing(10_000, 10_000));
		let share = t.share.clone();
		let hanging = tokio::spawn(async move { send(&share, "hang").await });
		t.fake.until_hanging(1).await;
		let replaced = std::time::Instant::now();
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		assert!(
			replaced.elapsed() < Duration::from_secs(1),
			"{:?}",
			replaced.elapsed()
		);
		assert_eq!(hanging.await.expect("joined").expect("answered"), "Z:");
		assert_eq!(t.fake.hanging(), 1, "the replaced map was not left to end");
		t.touch("release", "");
		t.fake.until_hanging(0).await;
		assert!(
			t.path("connection").exists(),
			"the late answer of the replaced map undid the new one"
		);
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert!(t.fake.running(watch), "the watch was stopped");
		assert_eq!(t.fake.watch().await, watch);
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		t.touch("lost", "67");
		until_runs(&t.log, 4).await;
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, MAPPED, MAPPED]);
		assert!(t.fake.running(watch), "the watch was stopped");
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
		assert!(t.fake.running(watch), "the watch was stopped");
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
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP, ROTATED]);
		assert!(t.fake.running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_map_during_the_watchs_back_off_reaches_the_watch_so_a_second_change_is_seen_at_once()
	{
		let t = Running::start(timing(10_000, 5000));
		let watch = t.mapped().await;
		t.touch("server", "rotated");
		t.touch("failing", &format!("1326 {}", now_ms()));
		until_runs(&t.log, 3).await;
		assert!(t.path("backoff").exists());
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert_eq!(runs(&t.path("remaps")), ["mapped"]);
		t.touch("server", "third");
		t.touch("failing", &format!("1326 {}", now_ms()));
		until_runs(&t.log, 5).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, UNMAP, ROTATED, UNMAP]);
		assert!(t.fake.running(watch), "the watch was stopped");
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
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(watches.counts(), (1, 0), "watched again without a map");
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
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
			Fake::new(dir.path(), &log).guestfs(),
			sharing(dir.path()),
			share.clone(),
			timing(10_000, 5000),
			watcher,
		));
		assert_eq!(
			send(&share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(
			send(&share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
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
			Fake::new(dir.path(), &log).guestfs(),
			sharing(dir.path()),
			share.clone(),
			timing(10_000, 5000),
			watcher,
		));
		assert_eq!(
			send(&share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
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
	}

	struct Configured {
		dir: tempfile::TempDir,
		log: PathBuf,
		fake: Fake,
		share: Arc<ShareState>,
		store: PathBuf,
		task: tokio::task::JoinHandle<()>,
	}

	impl Configured {
		fn start(timing: Timing, kept: Option<ShareLayout>) -> Self {
			let dir = tempfile::tempdir().expect("tempdir");
			let log = dir.path().join("runs");
			let fake = Fake::new(dir.path(), &log);
			let store = dir.path().join("store").join("share-layout.json");
			if let Some(kept) = &kept {
				LayoutStore::new(store.clone()).save(kept).expect("kept");
			}
			let share = ShareState::configurable();
			let task = tokio::spawn(keep_share(
				fake.guestfs(),
				LayoutStore::new(store.clone()).load(),
				share.clone(),
				Some(LayoutStore::new(store.clone())),
				timing,
				os_watcher(),
			));
			Self {
				dir,
				log,
				fake,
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
		assert!(matches!(
			send(&t.share, "right").await,
			Err(GuestError::NoShare(_))
		));
		assert_eq!(t.runs(), Vec::<String>::new(), "ran without a layout");
		assert_eq!(
			configure(&t.share, &first(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(t.runs(), [map_of(&first(), "right"), watch_of(&first())]);
		assert_eq!(t.kept(), Some(first()));
		let kept = std::fs::read_to_string(&t.store).expect("kept");
		assert!(!kept.contains("right"), "the secret was kept: {kept}");
		assert_eq!(
			configure(&t.share, &first(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		sleep(Duration::from_millis(200)).await;
		assert_eq!(t.runs().len(), 2, "mapped again: {:?}", t.runs());
		t.stop().await;
	}

	#[tokio::test]
	async fn the_same_layout_with_another_secret_maps_as_map_share_does() {
		let t = Configured::start(timing(10_000, 5000), None);
		let watch = {
			assert_eq!(
				configure(&t.share, &first(), "right")
					.await
					.expect("answered"),
				"Z:".to_owned()
			);
			t.fake.watch().await
		};
		assert_eq!(
			configure(&t.share, &first(), "rotated")
				.await
				.expect("answered"),
			"Z:".to_owned()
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
		assert!(t.fake.running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_changed_layout_removes_the_old_one_before_it_maps_and_links_the_new_one() {
		let t = Configured::start(timing(10_000, 5000), None);
		assert_eq!(
			configure(&t.share, &first(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
		);
		let old_watch = t.fake.watch().await;
		assert_eq!(
			configure(&t.share, &second(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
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
		assert!(
			t.fake.gone(old_watch).await,
			"the old layout's watch survived"
		);
		let new_watch = t.fake.newer(old_watch).await;
		assert!(t.fake.running(new_watch));
		assert_eq!(t.kept(), Some(second()));
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_changed_layout_removes_the_old_links_only_once_the_old_watch_stopped() {
		let t = Configured::start(timing(10_000, 5000), None);
		assert_eq!(
			configure(&t.share, &first(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
		);
		t.fake.watch().await;
		std::fs::write(t.path("note-ends"), "").expect("note ends");
		assert_eq!(
			configure(&t.share, &second(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(
			t.runs(),
			[
				map_of(&first(), "right"),
				watch_of(&first()),
				"watch ended secret=".to_owned(),
				remove_of(&first()),
				unmap_of(&first()),
				map_of(&second(), "right"),
				watch_of(&second()),
			]
		);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_layout_change_is_answered_only_once_the_new_link_is_made() {
		let t = Configured::start(timing(10_000, 5000), None);
		assert_eq!(
			configure(&t.share, &first(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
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
		assert_eq!(answer.await.expect("joined").expect("answered"), "Z:");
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
			Err(GuestError::InvalidLayout(InvalidLayout { reason })) => {
				assert!(reason.contains("system"), "{reason}")
			}
			other => panic!("{other:?}"),
		}
		match configure(&t.share, &first(), "").await {
			Err(GuestError::InvalidLayout(InvalidLayout { reason })) => {
				assert!(reason.contains("secret"), "{reason}")
			}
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
		let watch = t.fake.watch().await;
		sleep(Duration::from_millis(200)).await;
		assert_eq!(
			t.runs(),
			[watch_of(&first())],
			"mapped before the host's secret"
		);
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(t.runs(), [watch_of(&first()), map_of(&first(), "right")]);
		assert!(t.fake.running(watch), "the early watch was stopped");
		assert_eq!(
			configure(&t.share, &first(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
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
		t.fake.watch().await;
		let share = t.share.clone();
		let answer = tokio::spawn(async move { send(&share, "right").await });
		sleep(Duration::from_millis(800)).await;
		assert!(
			!answer.is_finished(),
			"an apply-failed from before the map answered"
		);
		std::fs::remove_file(t.path("applyfail")).expect("found");
		assert_eq!(answer.await.expect("joined").expect("answered"), "Z:");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_service_with_install_flags_takes_only_their_layout() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let share = ShareState::fixed(Some(first()));
		let task = tokio::spawn(keep_layout(
			Fake::new(dir.path(), &log).guestfs(),
			first().layout(),
			share.clone(),
			timing(100, 5000),
		));
		match configure(&share, &second(), "right").await {
			Err(GuestError::InvalidLayout(InvalidLayout { reason })) => {
				assert!(reason.contains("install flags"), "{reason}")
			}
			other => panic!("{other:?}"),
		}
		assert_eq!(
			configure(&share, &first(), "right")
				.await
				.expect("answered"),
			"Z:".to_owned()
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
		assert_eq!(answer.await.expect("joined").expect("answered"), "Z:");
		sleep(Duration::from_millis(600)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, ROTATED, UNMAP, ROTATED]);
		assert_eq!(
			std::fs::read_to_string(t.path("connection"))
				.expect("connected")
				.trim(),
			"rotated"
		);
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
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
		let checked = now_ms();
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
		t.touch("lost", &format!("1326 {checked}"));
		sleep(Duration::from_millis(500)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, ROTATED, UNMAP, ROTATED]);
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert!(t.fake.running(watch), "the watch was stopped");
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
		assert_eq!(t.runs(), [MAPPED, ROTATED, ROTATED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn a_new_secret_while_mapped_goes_through_1219_without_stopping_the_watch() {
		let t = Running::start(timing(10_000, 5000));
		let watch = t.mapped().await;
		let replaced = std::time::Instant::now();
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
		assert!(replaced.elapsed() < Duration::from_secs(1));
		assert_eq!(t.runs(), [MAPPED, WATCHING, ROTATED, UNMAP, ROTATED]);
		assert!(t.fake.running(watch), "the watch was stopped");
		assert_eq!(
			send(&t.share, "rotated").await.expect("answered"),
			"Z:".to_owned()
		);
		sleep(Duration::from_millis(200)).await;
		assert_eq!(t.runs().len(), 5, "mapped again: {:?}", t.runs());
		t.stop().await;
	}

	#[tokio::test]
	async fn a_restarted_service_maps_over_its_connection_without_cancelling_it() {
		let t = Running::start(timing(10_000, 5000));
		t.mapped().await;
		let t = t.restarted(timing(10_000, 5000)).await;
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert!(t.fake.running(watch), "the watch was stopped");
		t.stop().await;
	}

	#[tokio::test]
	async fn a_watch_that_ends_is_started_again_without_a_map() {
		let t = Running::start(timing(200, 5000));
		let first = t.mapped().await;
		t.touch("quit", "");
		until_runs(&t.log, 3).await;
		assert!(t.fake.gone(first).await);
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
		sleep(Duration::from_millis(300)).await;
		assert_eq!(t.runs(), [MAPPED, WATCHING, WATCHING]);
		let again = t.fake.newer(first).await;
		assert!(t.fake.running(again));
		t.stop().await;
	}

	#[tokio::test]
	async fn a_watch_that_cannot_make_the_link_leads_to_a_map_with_the_same_password() {
		let t = Running::start(timing(200, 5000));
		t.touch("noapply", "");
		failed_with(send(&t.share, "right").await, "bind link");
		until_runs(&t.log, 4).await;
		let all = t.runs();
		assert_eq!(&all[..2], [MAPPED, WATCHING], "{all:?}");
		let mut again = all[2..4].to_vec();
		again.sort();
		assert_eq!(again, [MAPPED, WATCHING], "{all:?}");
		std::fs::remove_file(t.path("noapply")).expect("found");
		assert_eq!(
			send(&t.share, "right").await.expect("answered"),
			"Z:".to_owned()
		);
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
		assert!(t.fake.running(watch));
		t.stop().await;
	}

	#[tokio::test]
	async fn dropping_the_layout_stops_its_watch_at_once() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let fake = Fake::new(dir.path(), &log);
		let share = ShareState::new();
		let mut layout = Box::pin(keep_layout(
			fake.guestfs(),
			sharing(dir.path()),
			share.clone(),
			timing(100, 5000),
		));
		let watch = tokio::select! {
			() = &mut layout => panic!("the layout ended"),
			watch = async {
				assert_eq!(send(&share, "right").await.expect("answered"), "Z:".to_owned());
				fake.watch().await
			} => watch,
		};
		assert!(fake.running(watch));
		drop(layout);
		std::thread::sleep(Duration::from_millis(300));
		assert!(!fake.running(watch), "the watch outlived its layout");
	}

	#[tokio::test]
	async fn failures_carry_their_os_code_and_a_late_call_is_told_apart() {
		let failure = called("map", Duration::from_secs(5), || -> anyhow::Result<()> {
			Err(fake_failure(1219))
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
		assert_eq!(ask(&host).await, "Z:");
		until_runs(&t.log, 2).await;
		agent.remove_direct(Address::User);
		host.remove_direct(Address::Agent(id));
		linked(&agent, &host);
		assert_eq!(ask(&host).await, "Z:");
		sleep(Duration::from_millis(200)).await;
		assert_eq!(runs(&t.log), [MAPPED, WATCHING]);
		t.stop().await;
	}

	#[tokio::test]
	async fn without_a_share_the_links_are_made_at_once() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let fake = Fake::new(dir.path(), &log);
		let layout = Layout {
			share: None,
			..sharing(dir.path())
		};
		let task = tokio::spawn(keep_layout(
			fake.guestfs(),
			layout,
			ShareState::new(),
			TIMING,
		));
		until_runs(&log, 1).await;
		let watch = fake.watch().await;
		assert!(fake.running(watch));
		task.abort();
		let _ = task.await;
		assert_eq!(runs(&log), [WATCHING]);
	}
}
