use std::{fmt, io};

use crate::generated::remowt::{
	editor, forward, fs, iroh_tunnel, nix_daemon, plugin, prompt, pty, subprocess, systemd,
};

macro_rules! error {
	($ty:ty, |$e:ident, $f:ident| $body:expr) => {
		impl fmt::Display for $ty {
			fn fmt(&self, $f: &mut fmt::Formatter<'_>) -> fmt::Result {
				let $e = self;
				$body
			}
		}
		impl std::error::Error for $ty {}
	};
}

error!(fs::Error, |e, f| f.write_str(match e {
	fs::Error::NotFound => "file not found",
	fs::Error::InvalidUtf8 => "file name/contents is not utf8",
	fs::Error::Unknown => "unknown fs error",
}));

error!(prompt::Error, |e, f| match e {
	prompt::Error::Cancel => write!(f, "user has cancelled input"),
	prompt::Error::InputError(v) => write!(f, "input error: {v}"),
	prompt::Error::Remote(v) => write!(f, "unknown remote error: {v}"),
});

error!(nix_daemon::Error, |e, f| match e {
	nix_daemon::Error::DaemonUnavailable(v) => write!(f, "nix daemon unavailable: {v}"),
	nix_daemon::Error::Tunnel(v) => write!(f, "tunnel socket unavailable: {v}"),
	nix_daemon::Error::Netrc(v) => write!(f, "staging netrc failed: {v}"),
});

error!(systemd::Error, |e, f| match e {
	systemd::Error::Failed(v) => write!(f, "systemd request failed: {v}"),
});

error!(pty::Error, |e, f| match e {
	pty::Error::Open(v) => write!(f, "openpty failed: {v}"),
	pty::Error::Spawn(v) => write!(f, "failed to spawn shell: {v}"),
	pty::Error::Connect(v) => write!(f, "failed to connect to forwarded socket: {v}"),
	pty::Error::NoSuchShell => write!(f, "no shell with that id"),
	pty::Error::Resize(v) => write!(f, "resize failed: {v}"),
	pty::Error::Io(v) => write!(f, "io error: {v}"),
});

impl From<io::Error> for pty::Error {
	fn from(e: io::Error) -> Self {
		pty::Error::Io(e.to_string())
	}
}

error!(editor::Error, |e, f| match e {
	editor::Error::Failed(v) => write!(f, "editor failed: {v}"),
});

error!(plugin::Error, |e, f| f.write_str(match e {
	plugin::Error::BadName => "plugin name must be a bare file name",
	plugin::Error::Spawn(v) => return write!(f, "spawning plugin failed: {v}"),
	plugin::Error::ConnectionWaitError => "failed to wait for connection, plugin process has died?",
	plugin::Error::Gone => "agent is shutting down",
}));

error!(subprocess::Error, |e, f| match e {
	subprocess::Error::Spawn(v) => write!(f, "spawn failed: {v}"),
	subprocess::Error::Connect(v) => write!(f, "connect to forwarded socket failed: {v}"),
	subprocess::Error::NoSuchProcess => write!(f, "no process with that id"),
	subprocess::Error::BadMerge => write!(f, "MergeWithStdout requires stdout=Socket"),
	subprocess::Error::BadSignal(v) => write!(f, "invalid signal: {v}"),
	subprocess::Error::Kill(v) => write!(f, "kill failed: {v}"),
	subprocess::Error::Io(v) => write!(f, "io error: {v}"),
});

impl From<io::Error> for subprocess::Error {
	fn from(e: io::Error) -> Self {
		subprocess::Error::Io(e.to_string())
	}
}

error!(iroh_tunnel::Error, |e, f| match e {
	iroh_tunnel::Error::Pipe(v) => write!(f, "iroh transport pipe unavailable: {v}"),
	iroh_tunnel::Error::Iroh(v) => write!(f, "iroh endpoint failed: {v}"),
});

error!(forward::Error, |e, f| match e {
	forward::Error::Tunnel(v) => write!(f, "tunnel unavailable: {v}"),
	forward::Error::Connect(c) => write!(f, "connect to {} failed: {}", c.addr, c.error),
	forward::Error::BadAddr(v) => write!(f, "invalid target address {v:?}"),
	forward::Error::NoIroh => {
		write!(
			f,
			"udp forward requires the iroh fast path, which is not established"
		)
	}
});
