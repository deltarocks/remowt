#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) use remowt_guestfs::layout::{Event, Layout as GuestLayout, LayoutWatch, remove};
pub(crate) use remowt_guestfs::share::{ShareSpec, map, unmap};
use tokio::sync::oneshot;
use tracing::info;

const WATCH_POLL: Duration = Duration::from_secs(1);

pub(crate) fn watch(layout: GuestLayout, events: Sender<Event>) -> anyhow::Result<LayoutWatch> {
	remowt_guestfs::layout::watch(
		layout,
		events,
		WATCH_POLL,
		remowt_guestfs::layout::SHARE_CHECK,
		true,
	)
}

pub(crate) fn os_code(error: &anyhow::Error) -> Option<i64> {
	remowt_guestfs::share::os_code(error).map(i64::from)
}

pub(crate) struct Late;

pub(crate) async fn bounded<T: Send + 'static>(
	what: &'static str,
	bound: Duration,
	call: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<anyhow::Result<T>, Late> {
	let (done, result) = oneshot::channel();
	let spawned = std::thread::Builder::new()
		.name(format!("guestfs {what}"))
		.spawn(move || {
			let started = Instant::now();
			let outcome = call();
			if let Err(outcome) = done.send(outcome) {
				info!(
					ok = outcome.is_ok(),
					code = outcome.as_ref().err().and_then(os_code),
					"the {what} the service stopped waiting for returned {:?} after it started",
					started.elapsed()
				);
			}
		});
	if let Err(e) = spawned {
		return Ok(Err(anyhow::anyhow!("starting the {what} thread: {e}")));
	}
	match tokio::time::timeout(bound, result).await {
		Ok(Ok(outcome)) => Ok(outcome),
		Ok(Err(_)) => Ok(Err(anyhow::anyhow!(
			"the {what} thread ended without an answer"
		))),
		Err(_) => Err(Late),
	}
}

#[derive(Clone, Default)]
pub(crate) struct Stops(Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>);

impl Stops {
	pub(crate) async fn waited(&self) {
		let stopping = std::mem::take(&mut *self.0.lock().expect("stops"));
		if stopping.is_empty() {
			return;
		}
		let _ = tokio::task::spawn_blocking(move || {
			for thread in stopping {
				let _ = thread.join();
			}
		})
		.await;
	}
}

pub(crate) struct Held {
	watch: Option<LayoutWatch>,
	stops: Stops,
}

impl Held {
	pub(crate) fn new(watch: LayoutWatch, stops: Stops) -> Self {
		Self {
			watch: Some(watch),
			stops,
		}
	}

	pub(crate) fn remapped(&self) {
		if let Some(watch) = &self.watch {
			watch.mapped().notify();
		}
	}
}

impl Drop for Held {
	fn drop(&mut self) {
		if let Some(watch) = self.watch.take() {
			let stopping = std::thread::Builder::new()
				.name("guestfs watch stop".to_owned())
				.spawn(move || drop(watch));
			if let Ok(thread) = stopping {
				self.stops.0.lock().expect("stops").push(thread);
			}
		}
	}
}
