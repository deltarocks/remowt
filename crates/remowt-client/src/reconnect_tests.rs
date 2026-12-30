use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use remowt_endpoints::subprocess::ExitStatus;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt::MakeWriter;

use crate::{DetachedOptions, Remowt, drain_to_tracing, spawn_reconnect_supervisor, testing};

const STEP: Duration = Duration::from_secs(20);

#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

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
	pub(crate) fn start() -> (Self, DefaultGuard) {
		let log = Self::default();
		let subscriber = tracing_subscriber::fmt()
			.with_ansi(false)
			.with_max_level(tracing::Level::INFO)
			.with_writer(log.clone())
			.finish();
		(log, tracing::subscriber::set_default(subscriber))
	}

	pub(crate) fn text(&self) -> String {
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

#[tokio::test]
async fn forwarded_lines_keep_their_level_and_say_it_once() {
	let (log, _guard) = Log::start();
	let lines = b" WARN remowt_endpoints::iroh_tunnel: one\n INFO remowt_agent: two\nERROR three\nDEBUG four\nplain five\nsix\n";
	drain_to_tracing(&lines[..], "agent".to_owned(), true)
		.await
		.expect("drained");
	let text = log.text();
	let logged: Vec<_> = text
		.lines()
		.map(|line| line.split_once('Z').expect("a time").1.trim_start())
		.collect();
	assert_eq!(
		logged,
		[
			"WARN remowt_client: remowt_endpoints::iroh_tunnel: one context=agent",
			"INFO remowt_client: remowt_agent: two context=agent",
			"ERROR remowt_client: three context=agent",
			"WARN remowt_client: plain five context=agent",
			"WARN remowt_client: six context=agent",
		]
	);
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

async fn waited() -> (Remowt, JoinHandle<Result<ExitStatus>>, tempfile::TempDir) {
	let (remowt, dir) = testing::local().await;
	let child = remowt
		.spawn_detached(DetachedOptions {
			program: "sleep".to_owned(),
			args: vec!["2".to_owned()],
			..Default::default()
		})
		.await
		.expect("spawned");
	let wait = tokio::spawn(async move { child.wait().await });
	sleep(Duration::from_millis(100)).await;
	(remowt, wait, dir)
}

#[tokio::test]
async fn waiting_for_a_process_ends_quietly_when_the_caller_closes_the_link() {
	let (log, _guard) = Log::start();
	let (remowt, wait, _dir) = waited().await;
	drop(remowt);
	let status = timeout(STEP, wait).await.expect("in time").expect("joined");
	assert!(status.is_err(), "{status:?}");
	assert_eq!(log.text(), "");
}

#[tokio::test]
async fn waiting_for_a_process_names_the_host_of_a_lost_link() {
	let (log, _guard) = Log::start();
	let (remowt, wait, _dir) = waited().await;
	remowt.rpc().remove_direct(remowt.agent());
	log.has("lost the link to this machine while waiting for a detached process")
		.await;
	let before = log.text();
	drop(remowt);
	let status = timeout(STEP, wait).await.expect("in time").expect("joined");
	assert!(status.is_err(), "{status:?}");
	assert_eq!(log.text(), before);
}
