use std::time::Duration;

use tokio::io::AsyncReadExt as _;
use tokio::time::{sleep, timeout};

use crate::reconnect_tests::Log;
use crate::{Remowt, SpawnOptions, StdioMode, testing};

const STEP: Duration = Duration::from_secs(20);
const UNCLOSED: &str = "Endpoint dropped without calling";
const REENCRYPT: &str = "sleep 1; head -c 300000 /dev/zero | tr '\\0' x";

async fn tunneled() -> (Remowt, tempfile::TempDir) {
	let (remowt, dir) = testing::local().await;
	timeout(STEP, remowt.try_setup_iroh())
		.await
		.expect("in time")
		.expect("a tunnel");
	timeout(STEP, async {
		while !remowt.datagram_router().is_direct() {
			sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("a direct path");
	(remowt, dir)
}

#[tokio::test]
async fn a_dropped_connection_closes_its_endpoint() {
	let (log, _guard) = Log::start();
	let (remowt, _dir) = tunneled().await;
	drop(remowt);
	sleep(Duration::from_millis(500)).await;
	assert!(!log.text().contains(UNCLOSED), "{}", log.text());
}

#[tokio::test]
async fn a_reencryption_finishes_when_the_owner_of_the_connection_lets_go() {
	let (log, _guard) = Log::start();
	let (remowt, _dir) = tunneled().await;
	let mut command = remowt.cmd("sh");
	command.args(["-c", REENCRYPT]);
	let reencrypting = tokio::spawn(command.run_string());
	sleep(Duration::from_millis(300)).await;
	drop(remowt);
	let secret = timeout(STEP, reencrypting)
		.await
		.expect("in time")
		.expect("no panic")
		.expect("reencrypted");
	assert_eq!(secret.len(), 300_000);
	sleep(Duration::from_millis(500)).await;
	assert!(!log.text().contains(UNCLOSED), "{}", log.text());
}

#[tokio::test]
async fn a_spawned_process_keeps_the_connection_it_runs_over() {
	let (log, _guard) = Log::start();
	let (remowt, _dir) = tunneled().await;
	let mut child = remowt
		.spawn(SpawnOptions {
			program: "sh".to_owned(),
			args: vec!["-c".to_owned(), REENCRYPT.to_owned()],
			stdout: StdioMode::Pipe,
			..Default::default()
		})
		.await
		.expect("spawned");
	drop(remowt);
	let mut out = Vec::new();
	let stdout = child.stdout.as_mut().expect("piped");
	timeout(STEP, stdout.read_to_end(&mut out))
		.await
		.expect("in time")
		.expect("read");
	assert_eq!(out.len(), 300_000);
	let status = timeout(STEP, child.wait()).await.expect("in time");
	assert_eq!(status.expect("waited"), Some(0));
	sleep(Duration::from_millis(500)).await;
	assert!(!log.text().contains(UNCLOSED), "{}", log.text());
}

#[tokio::test]
async fn a_cancelled_setup_closes_its_endpoint() {
	let (log, _guard) = Log::start();
	let (remowt, _dir) = testing::local().await;
	let cancelled = timeout(Duration::from_millis(50), remowt.try_setup_iroh()).await;
	assert!(cancelled.is_err());
	remowt.0.net.close().await;
	drop(remowt);
	assert!(!log.text().contains(UNCLOSED), "{}", log.text());
}

#[tokio::test]
async fn a_closed_network_leaves_no_endpoint_open() {
	let (log, _guard) = Log::start();
	let (remowt, _dir) = tunneled().await;
	let net = remowt.0.net.clone();
	let endpoint = {
		let owned = remowt.0.iroh.endpoint.lock().expect("lock");
		iroh::Endpoint::clone(owned.as_ref().expect("a tunnel"))
	};
	net.close().await;
	assert!(endpoint.is_closed());
	drop((remowt, net, endpoint));
	assert!(!log.text().contains(UNCLOSED), "{}", log.text());
}
