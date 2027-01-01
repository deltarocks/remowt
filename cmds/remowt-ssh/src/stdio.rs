use std::io;
use std::os::fd::RawFd;
use std::pin::Pin;
use std::task::{Context, Poll};

use nix::libc;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::io::unix::AsyncFd;

pub(crate) struct AsyncStdin {
	fd: AsyncFd<RawFd>,
	original_flags: i32,
}

impl AsyncStdin {
	pub fn new() -> io::Result<Self> {
		let raw = libc::STDIN_FILENO;
		// SAFETY: F_GETFL/F_SETFL round-trip on a valid fd.
		let original_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
		if original_flags < 0 {
			return Err(io::Error::last_os_error());
		}
		if unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } < 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(Self {
			fd: unsafe { AsyncFd::register(raw)? },
			original_flags,
		})
	}
}

impl Drop for AsyncStdin {
	fn drop(&mut self) {
		// SAFETY: restoring the flags we saved on a valid fd.
		unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFL, self.original_flags) };
	}
}

impl AsyncRead for AsyncStdin {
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
				let fd = *inner.get_ref();
				// SAFETY: writing into `unfilled`'s own backing storage.
				let n = unsafe { libc::read(fd, unfilled.as_mut_ptr().cast(), unfilled.len()) };
				if n < 0 {
					Err(io::Error::last_os_error())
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

pub(crate) struct AsyncStdout {
	fd: AsyncFd<RawFd>,
	original_flags: i32,
}

impl AsyncStdout {
	pub fn new() -> io::Result<Self> {
		let raw = libc::STDOUT_FILENO;
		let original_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
		if original_flags < 0 {
			return Err(io::Error::last_os_error());
		}
		if unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } < 0 {
			return Err(io::Error::last_os_error());
		}
		match unsafe { AsyncFd::register(raw) } {
			Ok(fd) => Ok(Self { fd, original_flags }),
			Err(e) => {
				unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags) };
				Err(e.into())
			}
		}
	}
}

impl Drop for AsyncStdout {
	fn drop(&mut self) {
		unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, self.original_flags) };
	}
}

impl AsyncWrite for AsyncStdout {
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
				let n = unsafe { libc::write(*inner.get_ref(), buf.as_ptr().cast(), buf.len()) };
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
