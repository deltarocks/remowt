use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::IntoRawHandle as _;
use std::time::Duration;

use crate::LinkEnded;
use anyhow::{Context as _, Result};
use bifrostlink::Rpc;
use remowt_link_shared::BifConfig;
use remowt_link_shared::session::{Medium, serve_agent};
use tokio::net::windows::named_pipe::{NamedPipeClient, ServerOptions};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

const REOPEN: Duration = Duration::from_millis(500);

fn serial_path(name: &str) -> String {
	if name.starts_with(r"\\") {
		name.to_owned()
	} else {
		format!(r"\\.\Global\{name}")
	}
}

fn open_serial(path: &str) -> Result<NamedPipeClient> {
	let file = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.custom_flags(FILE_FLAG_OVERLAPPED)
		.open(path)
		.with_context(|| format!("opening {path}"))?;
	Ok(unsafe { NamedPipeClient::from_raw_handle(file.into_raw_handle()) }?)
}

pub async fn serve_serial(rpc: &Rpc<BifConfig>, name: &str, on_end: LinkEnded) -> Result<()> {
	let path = serial_path(name);
	debug!("serving the link on {path}");
	loop {
		let port = open_serial(&path)?;
		let (reader, writer) = tokio::io::split(port);
		if let Err(e) = serve_agent(rpc, reader, writer, Medium::Serial, &*on_end).await {
			warn!("serial session on {path} failed, opening it again: {e}");
		}
		tokio::time::sleep(REOPEN).await;
	}
}

pub async fn serve_pipe(rpc: &Rpc<BifConfig>, name: &str, on_end: LinkEnded) -> Result<()> {
	let path = format!(r"\\.\pipe\{name}");
	let mut server = ServerOptions::new()
		.first_pipe_instance(true)
		.reject_remote_clients(true)
		.create(&path)
		.with_context(|| format!("creating {path}"))?;
	debug!("serving the link on {path}");
	let mut current: Option<JoinHandle<()>> = None;
	loop {
		server.connect().await?;
		let connected = server;
		server = ServerOptions::new()
			.reject_remote_clients(true)
			.create(&path)
			.with_context(|| format!("creating {path}"))?;
		if let Some(previous) = current.take() {
			debug!("host reconnected, replacing the previous session");
			previous.abort();
			on_end();
		}
		let rpc = rpc.clone();
		let on_end = on_end.clone();
		current = Some(tokio::spawn(async move {
			let (reader, writer) = tokio::io::split(connected);
			if let Err(e) = serve_agent(&rpc, reader, writer, Medium::Connection, &*on_end).await {
				warn!("named pipe session failed: {e}");
			}
		}));
	}
}
