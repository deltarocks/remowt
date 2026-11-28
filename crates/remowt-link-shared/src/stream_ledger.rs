use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::iroh_tunnel::MAX_STREAMS;

const QUIET: Duration = Duration::from_secs(60);
const PRESSURE: usize = MAX_STREAMS as usize * 3 / 4;
const PRESSURE_WARN_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub struct Ledger(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
	next: u64,
	opened: u64,
	held: HashMap<u64, Arc<Entry>>,
	waiting: HashMap<u64, (String, Instant)>,
	warned: Option<Instant>,
}

struct Entry {
	purpose: String,
	opened: Instant,
	activity: Mutex<Activity>,
}

#[derive(Default)]
struct Activity {
	received: u64,
	sent: u64,
	last_received: Option<Instant>,
	last_sent: Option<Instant>,
	peer_closed: bool,
	closed: bool,
}

pub struct Held {
	id: u64,
	entry: Arc<Entry>,
	ledger: Weak<Mutex<State>>,
}

pub struct Waiting {
	id: u64,
	ledger: Weak<Mutex<State>>,
}

impl Ledger {
	pub fn wait(&self, purpose: &str) -> Waiting {
		let mut state = self.0.lock().expect("not poisoned");
		let id = state.next;
		state.next += 1;
		state
			.waiting
			.insert(id, (purpose.to_owned(), Instant::now()));
		Waiting {
			id,
			ledger: Arc::downgrade(&self.0),
		}
	}

	pub fn hold(&self, purpose: &str) -> Held {
		let entry = Arc::new(Entry {
			purpose: purpose.to_owned(),
			opened: Instant::now(),
			activity: Mutex::default(),
		});
		let mut state = self.0.lock().expect("not poisoned");
		let id = state.next;
		state.next += 1;
		state.opened += 1;
		state.held.insert(id, entry.clone());
		if state.held.len() >= PRESSURE
			&& state
				.warned
				.is_none_or(|at| at.elapsed() >= PRESSURE_WARN_EVERY)
		{
			state.warned = Some(Instant::now());
			warn!("iroh link running out of streams: {}", summarize(&state));
		}
		Held {
			id,
			entry,
			ledger: Arc::downgrade(&self.0),
		}
	}

	pub fn report(&self) -> String {
		summarize(&self.0.lock().expect("not poisoned"))
	}
}

#[derive(Default)]
struct Group {
	count: usize,
	oldest: Duration,
	waiting_on_us: usize,
	waiting_on_peer: usize,
	peer_closed: usize,
	finished: usize,
	received: u64,
	sent: u64,
}

fn summarize(state: &State) -> String {
	let now = Instant::now();
	let mut groups: BTreeMap<&str, Group> = BTreeMap::new();
	for entry in state.held.values() {
		let activity = entry.activity.lock().expect("not poisoned");
		let group = groups.entry(entry.purpose.as_str()).or_default();
		group.count += 1;
		group.oldest = group.oldest.max(now - entry.opened);
		group.received += activity.received;
		group.sent += activity.sent;
		match (activity.peer_closed, activity.closed) {
			(true, true) => {
				group.finished += 1;
				continue;
			}
			(true, false) => {
				group.peer_closed += 1;
				continue;
			}
			_ => {}
		}
		let last = [
			Some(entry.opened),
			activity.last_received,
			activity.last_sent,
		]
		.into_iter()
		.flatten()
		.max()
		.expect("opened is always set");
		if now - last < QUIET {
			continue;
		}
		if activity.last_sent > activity.last_received {
			group.waiting_on_peer += 1;
		} else {
			group.waiting_on_us += 1;
		}
	}

	let mut out = format!(
		"{}/{MAX_STREAMS} streams held, {} opened in total",
		state.held.len(),
		state.opened
	);
	if !state.waiting.is_empty() {
		let oldest = state
			.waiting
			.values()
			.map(|(_, since)| now - *since)
			.max()
			.unwrap_or_default();
		let mut purposes: BTreeMap<&str, usize> = BTreeMap::new();
		for (purpose, _) in state.waiting.values() {
			*purposes.entry(purpose).or_default() += 1;
		}
		let purposes = purposes
			.iter()
			.map(|(purpose, count)| format!("{purpose} {count}"))
			.collect::<Vec<_>>()
			.join(", ");
		let _ = write!(
			out,
			", {} waiting to open for up to {} ({purposes})",
			state.waiting.len(),
			age(oldest)
		);
	}
	for (purpose, group) in &groups {
		let _ = write!(
			out,
			"; {purpose}: {} (oldest {}, {} in / {} out",
			group.count,
			age(group.oldest),
			size(group.received),
			size(group.sent)
		);
		for (count, what) in [
			(group.waiting_on_us, "waiting on us"),
			(group.waiting_on_peer, "waiting on peer"),
			(group.peer_closed, "closed by peer, still held"),
			(group.finished, "closed both ways, not dropped yet"),
		] {
			if count != 0 {
				let _ = write!(out, ", {count} {what}");
			}
		}
		out.push(')');
	}
	if groups
		.values()
		.any(|g| g.waiting_on_us + g.waiting_on_peer != 0)
	{
		let _ = write!(out, "; waiting = silent for over {}", age(QUIET));
	}
	out
}

fn age(d: Duration) -> String {
	let secs = d.as_secs();
	match secs {
		0..60 => format!("{secs}s"),
		60..3600 => format!("{}m{}s", secs / 60, secs % 60),
		_ => format!("{}h{}m", secs / 3600, secs % 3600 / 60),
	}
}

fn size(bytes: u64) -> String {
	const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
	let mut value = bytes as f64;
	let mut unit = 0;
	while value >= 1024.0 && unit + 1 < UNITS.len() {
		value /= 1024.0;
		unit += 1;
	}
	if unit == 0 {
		format!("{bytes}B")
	} else {
		format!("{value:.1}{}", UNITS[unit])
	}
}

impl Held {
	fn activity(&self) -> std::sync::MutexGuard<'_, Activity> {
		self.entry.activity.lock().expect("not poisoned")
	}

	pub fn received(&self, bytes: usize) {
		let mut activity = self.activity();
		activity.received += bytes as u64;
		activity.last_received = Some(Instant::now());
	}

	pub fn sent(&self, bytes: usize) {
		let mut activity = self.activity();
		activity.sent += bytes as u64;
		activity.last_sent = Some(Instant::now());
	}

	pub fn peer_closed(&self) {
		self.activity().peer_closed = true;
	}

	pub fn closed(&self) {
		self.activity().closed = true;
	}
}

impl Drop for Held {
	fn drop(&mut self) {
		if let Some(state) = self.ledger.upgrade() {
			state.lock().expect("not poisoned").held.remove(&self.id);
		}
	}
}

impl Drop for Waiting {
	fn drop(&mut self) {
		if let Some(state) = self.ledger.upgrade() {
			state.lock().expect("not poisoned").waiting.remove(&self.id);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn report_groups_by_purpose() {
		let ledger = Ledger::default();
		let a = ledger.hold("nix-daemon");
		let b = ledger.hold("nix-daemon");
		let _c = ledger.hold("proc-stdout");
		let waiting = ledger.wait("nix-daemon");
		a.sent(2048);
		b.peer_closed();

		let report = ledger.report();
		assert!(
			report.starts_with("3/1024 streams held, 3 opened in total"),
			"{report}"
		);
		assert!(report.contains("1 waiting to open"), "{report}");
		assert!(report.contains("nix-daemon: 2 ("), "{report}");
		assert!(report.contains("0B in / 2.0KiB out"), "{report}");
		assert!(report.contains("1 closed by peer, still held"), "{report}");
		assert!(report.contains("proc-stdout: 1 ("), "{report}");

		drop(waiting);
		drop(a);
		let report = ledger.report();
		assert!(
			report.starts_with("2/1024 streams held, 3 opened in total;"),
			"{report}"
		);
		assert!(!report.contains("waiting to open"), "{report}");
	}
}
