use std::time::{Duration, Instant};

use bifrostlink::RpcError;

const RETRY: Duration = Duration::from_millis(100);
/// Longer than an agent keeps the capabilities of a client that left, so that it is the agent that
/// decides whether one is lost.
const PATIENCE: Duration = Duration::from_secs(120);

/// Waits out losses of the link in calls on resumable capabilities, which fail at once while the
/// link is down.
#[derive(Default)]
pub(crate) struct Outage(Option<Instant>);

impl Outage {
	pub(crate) fn over(&mut self) {
		self.0 = None;
	}

	/// Whether the call that failed with the error is worth repeating.
	pub(crate) async fn passes(&mut self, error: &RpcError) -> bool {
		if !matches!(error, RpcError::Disconnected) {
			return false;
		}
		let since = *self.0.get_or_insert_with(Instant::now);
		if since.elapsed() > PATIENCE {
			return false;
		}
		tokio::time::sleep(RETRY).await;
		true
	}
}
