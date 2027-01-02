use std::io;
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll};

use camino::Utf8PathBuf;
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::libc;
use nix::pty::{OpenptyResult, Winsize, openpty};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};
use tokio::process::{Child, ChildStdin};
use tracing::warn;

use remowt_link_shared::generated::remowt::pty::{OpenFailed, ResizeFailed, SpawnFailed};

use super::{Error, Foreground, ShellSpec};
use crate::subprocess::{ExitStatus, exit_status};

pub struct Shell {
	pub output: ReadHalf<AsyncPty>,
	pub input: WriteHalf<AsyncPty>,
	pub resizer: Arc<Resizer>,
	pub process: Process,
	pub program: String,
}

pub struct Resizer(OwnedFd);

impl Resizer {
	pub fn resize<E: From<ResizeFailed>>(&self, cols: u16, rows: u16) -> Result<(), E> {
		let ws = libc::winsize {
			ws_row: rows,
			ws_col: cols,
			ws_xpixel: 0,
			ws_ypixel: 0,
		};
		// SAFETY: `self.0` is a live PTY master
		let rc = unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
		if rc < 0 {
			return Err(ResizeFailed {
				message: io::Error::last_os_error().to_string(),
			}
			.into());
		}
		Ok(())
	}

	pub fn foreground(&self) -> Foreground {
		let asked = |request| {
			let mut pid: libc::pid_t = 0;
			let rc = unsafe { libc::ioctl(self.0.as_raw_fd(), request, &mut pid) };
			(rc == 0 && pid > 0).then_some(pid)
		};
		let pids = [asked(libc::TIOCGPGRP as _), asked(libc::TIOCGSID as _)];
		let first = |of: fn(i32) -> Option<String>| pids.into_iter().flatten().find_map(of);
		Foreground {
			program: first(program),
			cwd: first(directory).map(Utf8PathBuf::from),
		}
	}
}

fn program(pid: i32) -> Option<String> {
	let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
	let first = line.split(|byte| *byte == 0).next()?;
	let name = String::from_utf8_lossy(first).into_owned();
	let name = name.rsplit('/').next()?.trim_start_matches('-');
	(!name.is_empty()).then(|| name.to_owned())
}

fn directory(pid: i32) -> Option<String> {
	let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
	let cwd = cwd.into_os_string().into_string().ok()?;
	std::path::Path::new(&cwd).is_dir().then_some(cwd)
}

pub struct Process {
	guard: Child,
	control: Option<ChildStdin>,
}

impl Process {
	pub async fn end(mut self) -> ExitStatus {
		drop(self.control.take());
		match self.guard.wait().await {
			Ok(status) => exit_status(status),
			Err(e) => {
				warn!("waiting for the shell's guard failed: {e}");
				ExitStatus::Unknown
			}
		}
	}
}

pub async fn spawn(spec: ShellSpec) -> Result<Shell, Error> {
	let ws = Winsize {
		ws_row: spec.rows,
		ws_col: spec.cols,
		ws_xpixel: 0,
		ws_ypixel: 0,
	};
	let open = |e: nix::Error| {
		Error::OpenFailed(OpenFailed {
			message: e.to_string(),
		})
	};
	let OpenptyResult { master, slave } = openpty(Some(&ws), None).map_err(open)?;
	fcntl(&master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(open)?;
	let tty = fcntl(&slave, FcntlArg::F_DUPFD_CLOEXEC(3)).map_err(open)?;
	let tty = unsafe { OwnedFd::from_raw_fd(tty) };
	drop(slave);

	let program = spec
		.program
		.unwrap_or_else(|| std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned()));

	let mut cmd = tokio::process::Command::new("/proc/self/exe");
	cmd.arg0("remowt-agent")
		.arg(super::GUARD)
		.arg(tty.as_raw_fd().to_string())
		.arg("--")
		.arg(&program)
		.args(&spec.args);
	if spec.env_clear {
		cmd.env_clear();
	}
	cmd.env("TERM", &spec.term);
	for var in spec.env {
		cmd.env(var.key, var.value);
	}
	match spec.cwd {
		Some(cwd) => {
			cmd.current_dir(cwd);
		}
		None => {
			if let Ok(home) = std::env::var("HOME") {
				cmd.current_dir(home);
			}
		}
	}
	cmd.stdin(Stdio::piped());
	cmd.stdout(Stdio::piped());
	cmd.stderr(Stdio::inherit());
	let raw = tty.as_raw_fd();
	unsafe {
		cmd.pre_exec(move || {
			if libc::fcntl(raw, libc::F_SETFD, 0) < 0 {
				return Err(io::Error::last_os_error());
			}
			Ok(())
		});
	}

	let mut guard = cmd.spawn().map_err(|e| {
		Error::SpawnFailed(SpawnFailed {
			message: e.to_string(),
		})
	})?;
	drop(tty);
	let control = guard.stdin.take();
	let mut report = String::new();
	if let Some(mut out) = guard.stdout.take() {
		let _ = out.read_to_string(&mut report).await;
	}
	let process = Process { guard, control };
	if !report.is_empty() {
		process.end().await;
		return Err(Error::SpawnFailed(SpawnFailed {
			message: report.trim_end().to_owned(),
		}));
	}
	let resizer = match master.try_clone() {
		Ok(fd) => Arc::new(Resizer(fd)),
		Err(e) => return Err(fail(process, e)),
	};
	let pty = match AsyncPty::new(master) {
		Ok(pty) => pty,
		Err(e) => return Err(fail(process, e)),
	};
	let (output, input) = tokio::io::split(pty);
	Ok(Shell {
		output,
		input,
		resizer,
		process,
		program,
	})
}

fn fail(process: Process, e: io::Error) -> Error {
	tokio::spawn(process.end());
	e.into()
}

pub struct AsyncPty {
	fd: AsyncFd<OwnedFd>,
}

impl AsyncPty {
	fn new(fd: OwnedFd) -> io::Result<Self> {
		let raw = fd.as_raw_fd();
		// SAFETY: standard F_GETFL/F_SETFL round-trip on a valid fd.
		unsafe {
			let flags = libc::fcntl(raw, libc::F_GETFL);
			if flags < 0 {
				return Err(io::Error::last_os_error());
			}
			if libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
				return Err(io::Error::last_os_error());
			}
			Ok(Self {
				fd: AsyncFd::register(fd)?,
			})
		}
	}
}

impl AsyncRead for AsyncPty {
	fn poll_read(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		loop {
			let mut guard = match this.fd.poll_read_ready(cx) {
				Poll::Ready(Ok(g)) => g,
				Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
				Poll::Pending => return Poll::Pending,
			};
			let unfilled = buf.initialize_unfilled();
			let res = guard.try_io(|inner| {
				let fd = inner.get_ref().as_raw_fd();
				// SAFETY: writing into `unfilled`'s own backing storage.
				let n = unsafe { libc::read(fd, unfilled.as_mut_ptr().cast(), unfilled.len()) };
				if n < 0 {
					let err = io::Error::last_os_error();
					if err.raw_os_error() == Some(libc::EIO) {
						Ok(0)
					} else {
						Err(err)
					}
				} else {
					Ok(n as usize)
				}
			});
			match res {
				Ok(Ok(n)) => {
					buf.advance(n);
					return Poll::Ready(Ok(()));
				}
				Ok(Err(e)) => return Poll::Ready(Err(e)),
				Err(_would_block) => continue,
			}
		}
	}
}

impl AsyncWrite for AsyncPty {
	fn poll_write(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<io::Result<usize>> {
		let this = self.get_mut();
		loop {
			let mut guard = match this.fd.poll_write_ready(cx) {
				Poll::Ready(Ok(g)) => g,
				Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
				Poll::Pending => return Poll::Pending,
			};
			let res = guard.try_io(|inner| {
				let fd = inner.get_ref().as_raw_fd();
				// SAFETY: reading from `buf` for `buf.len()` bytes.
				let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
				if n < 0 {
					Err(io::Error::last_os_error())
				} else {
					Ok(n as usize)
				}
			});
			match res {
				Ok(r) => return Poll::Ready(r),
				Err(_would_block) => continue,
			}
		}
	}

	fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}
}
