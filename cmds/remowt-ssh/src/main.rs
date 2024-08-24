use std::borrow::Cow;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, ensure};
use async_trait::async_trait;
use bifrostlink::Rpc;
use clap::Parser;
use remowt_link_shared::Address;
use russh::client::{connect, Config, Handler, Session};
use tempdir::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixSocket;

#[derive(Parser)]
struct Opts {
	host: String,
}

struct MyHandler {
	host: String,
	port: u16,
}
#[async_trait]
impl Handler for MyHandler {
	type Error = russh::Error;
	async fn check_server_key(
		&mut self,
		server_public_key: &russh_keys::key::PublicKey,
	) -> Result<bool, Self::Error> {
		Ok(russh_keys::check_known_hosts(
			&self.host,
			self.port,
			&server_public_key,
		)?)
	}
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
	let rpc = Rpc::<Address, remowt_link_shared::Error>::new(Address::User);
	tracing_subscriber::fmt::init();
	let opts = Opts::parse();

	let conf = dbg!(russh_config::parse_home(&opts.host)?);
	println!("connect");
	let mut sess = connect(
		Arc::new(Config {
			..Default::default()
		}),
		dbg!((conf.host_name.clone(), conf.port)),
		MyHandler {
			host: conf.host_name,
			port: conf.port,
		},
	)
	.await?;
	println!("agent");
	let mut agent = russh_keys::agent::client::AgentClient::connect_env().await?;
	for ele in agent.request_identities().await? {
		let (_agent, res) = sess.authenticate_future(conf.user.clone(), ele, agent).await;
		agent = _agent;
		if res? {
			break;
		}
	}
	// let sess = Session::connect(opts.host, openssh::KnownHosts::Strict).await?;

	let socket = UnixSocket::new_stream()?;

	println!("mktemp");
	let mut cmd_chan = sess.channel_open_session().await?;
	cmd_chan
		.exec(true, "mktemp -d remowt.XXXXXXXXXXXX --tmpdir")
		.await?;
	let mut stdout = vec![];
	loop {
		let Some(msg) = cmd_chan.wait().await else {
			bail!("unexpected channel end");
		};
		match msg {
			russh::ChannelMsg::Data { data } => stdout.extend(data.as_ref()),
			russh::ChannelMsg::ExitStatus { exit_status } => {
				if exit_status != 0 {
					bail!("mktemp failed");
				}
				break;
			}
			_ => {}
		}
	}

	ensure!(stdout.ends_with(b"\n"));
	stdout.pop();

	// Remote host is not neccessary linux, openssh crate makes incorrect assumptions here.
	// TODO: Remove on local close.
	let remote_dir = PathBuf::from(OsString::from_vec(stdout));
	let remote_socket = remote_dir.join("primary.sock");

	let local_dir = TempDir::new("remowt")?;
	let local_socket = local_dir.path().join("primary.sock");

	println!("listen");
	socket.bind(&local_socket)?;
	let listener = socket.listen(1)?;

	eprintln!("forward socket");

	let mut sock = sess
		.channel_open_direct_streamlocal(dbg!(remote_socket.to_str().expect("path is utf-8")))
		.await?;

	eprintln!("wait");
	while let Some(v) = sock.wait().await {
		dbg!(v);
	}

	eprintln!("spawn agent");

	// let _agent = sess
	// 	.command("/home/lach/.remowt/remowt-agent")
	// 	.arg("agent-real")
	// 	.arg("--path")
	// 	.arg(remote_socket.to_str().expect("path is utf-8"))
	// 	.spawn()
	// 	.await?;
	//
	// let (mut conn, _) = listener.accept().await?;
	// let mut buf = [0u8; 13];
	// conn.read_exact(&mut buf).await?;
	// assert_eq!(&buf, b"REMOWT_HELLO\0");
	// conn.write_all(b"REMOWT_EHLO\0").await?;
	//
	// println!("handshake complete!");

	Ok(())
}
