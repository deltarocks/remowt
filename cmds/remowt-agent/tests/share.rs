#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use bifrostlink::{Rpc, Rtt};
use remowt_link_shared::generated::remowt::guest::Error as GuestError;
use remowt_link_shared::generated::remowt::guest::service::Client as GuestClient;
use remowt_link_shared::port::child_port;
use remowt_link_shared::{Address, BifConfig, ConnId};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const STEP: Duration = Duration::from_secs(20);

fn over_stdio(binary: PathBuf) -> (Child, Rpc<BifConfig>, GuestClient<BifConfig>) {
	let id = ConnId::generate();
	let mut agent = Command::new(binary)
		.args(["real-agent", "--local", "--id", &id.to_string()])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit())
		.kill_on_drop(true)
		.spawn()
		.expect("the agent starts");
	let rpc = Rpc::<BifConfig>::new(Address::User);
	rpc.add_direct(
		Address::Agent(id),
		child_port(
			agent.stdout.take().expect("piped"),
			agent.stdin.take().expect("piped"),
		),
		Rtt(0),
	)
	.expect("fresh link");
	let client = GuestClient::new(rpc.remote(Address::Agent(id)));
	(agent, rpc, client)
}

#[tokio::test]
async fn an_agent_without_a_share_answers_no_share() {
	let (_agent, _rpc, client) = over_stdio(PathBuf::from(env!("CARGO_BIN_EXE_remowt-agent")));
	let answer = timeout(STEP, client.map_share("hunter2".to_owned()))
		.await
		.expect("in time")
		.expect("linked");
	assert_eq!(answer, Err(GuestError::NoShare));
}

#[tokio::test]
async fn an_old_agent_answers_map_share_with_an_error() {
	let Some(old) = std::env::var_os("REMOWT_OLD_AGENT") else {
		eprintln!("skipped: REMOWT_OLD_AGENT is not set");
		return;
	};
	let (_agent, _rpc, client) = over_stdio(PathBuf::from(old));
	let answer = timeout(STEP, client.map_share("hunter2".to_owned()))
		.await
		.expect("in time");
	eprintln!("an old agent answers map_share with {answer:?}");
	assert!(answer.is_err());
}

fn backing() -> remowt_link_shared::generated::remowt::guest::ShareBacking {
	remowt_link_shared::generated::remowt::guest::ShareBacking {
		server: "192.168.49.1".to_owned(),
		port: Some(8457),
		share: "project".to_owned(),
		user: "remowt".to_owned(),
	}
}

#[tokio::test]
async fn an_agent_without_a_share_answers_configure_share_with_no_share() {
	let (_agent, _rpc, client) = over_stdio(PathBuf::from(env!("CARGO_BIN_EXE_remowt-agent")));
	let answer = timeout(
		STEP,
		client.configure_share(
			r"D:\ws\project".to_owned(),
			backing(),
			vec!["target".to_owned()],
			"hunter2".to_owned(),
		),
	)
	.await
	.expect("in time")
	.expect("linked");
	assert_eq!(answer, Err(GuestError::NoShare));
}

#[tokio::test]
async fn an_old_agent_answers_configure_share_with_an_error() {
	let Some(old) = std::env::var_os("REMOWT_OLD_AGENT") else {
		eprintln!("skipped: REMOWT_OLD_AGENT is not set");
		return;
	};
	let (_agent, _rpc, client) = over_stdio(PathBuf::from(old));
	let answer = timeout(
		STEP,
		client.configure_share(
			r"D:\ws\project".to_owned(),
			backing(),
			vec!["target".to_owned()],
			"hunter2".to_owned(),
		),
	)
	.await
	.expect("in time");
	eprintln!("an old agent answers configure_share with {answer:?}");
	assert!(answer.is_err());
}
