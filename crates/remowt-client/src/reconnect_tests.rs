use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt::MakeWriter;

use crate::{Remowt, spawn_reconnect_supervisor, testing};

const STEP: Duration = Duration::from_secs(20);

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		self.0.lock().expect("lock").extend_from_slice(bytes);
		Ok(bytes.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

impl MakeWriter<'_> for Log {
	type Writer = Self;

	fn make_writer(&self) -> Self {
		self.clone()
	}
}

impl Log {
	fn start() -> (Self, DefaultGuard) {
		let log = Self::default();
		let subscriber = tracing_subscriber::fmt()
			.with_ansi(false)
			.with_max_level(tracing::Level::INFO)
			.with_writer(log.clone())
			.finish();
		(log, tracing::subscriber::set_default(subscriber))
	}

	fn text(&self) -> String {
		String::from_utf8(self.0.lock().expect("lock").clone()).expect("utf8")
	}

	async fn has(&self, wanted: &str) {
		let found = timeout(STEP, async {
			while !self.text().contains(wanted) {
				sleep(Duration::from_millis(10)).await;
			}
		});
		assert!(found.await.is_ok(), "no {wanted:?} in {}", self.text());
	}
}

async fn supervised() -> (Remowt, oneshot::Sender<()>, tempfile::TempDir) {
	let (remowt, dir) = testing::local().await;
	let (close, closed) = oneshot::channel();
	spawn_reconnect_supervisor(&remowt, closed);
	(remowt, close, dir)
}

#[tokio::test]
async fn a_link_that_the_caller_closed_is_not_reported() {
	let (log, _guard) = Log::start();
	let (remowt, close, _dir) = supervised().await;
	drop(remowt);
	close.send(()).expect("supervised");
	sleep(Duration::from_millis(200)).await;
	assert_eq!(log.text(), "");
}

#[tokio::test]
async fn a_lost_link_is_reported_with_its_host_until_the_caller_closes_it() {
	let (log, _guard) = Log::start();
	let (remowt, close, _dir) = supervised().await;
	close.send(()).expect("supervised");
	log.has("WARN remowt_client: lost the link to this machine, reconnecting")
		.await;
	log.has("reconnecting to this machine failed").await;
	drop(remowt);
	let before = log.text();
	sleep(Duration::from_millis(1500)).await;
	assert_eq!(log.text(), before);
}
