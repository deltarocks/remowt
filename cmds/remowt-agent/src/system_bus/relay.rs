use std::io::{self, IoSlice, IoSliceMut, Read as _, Write as _};
use std::net::Shutdown;
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use nix::cmsg_space;
use nix::errno::Errno;
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};

const RELEASE_LIMIT: Duration = Duration::from_secs(5);
const MAX_FDS: usize = 253;

pub fn relay(bus: &Path) -> anyhow::Result<()> {
	let mut gate = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
	let client = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
	gate.set_nonblocking(false)?;
	client.set_nonblocking(false)?;
	gate.read_exact(&mut [0])
		.context("waiting for the session")?;
	let bus = UnixStream::connect(bus).context("connecting to the system bus")?;

	let (from, to) = (client.try_clone()?, bus.try_clone()?);
	std::thread::spawn(move || {
		let _ = pump(&from, &to);
		let _ = to.shutdown(Shutdown::Write);
	});
	let _ = pump(&bus, &client);
	let _ = client.shutdown(Shutdown::Both);

	gate.write_all(&[0])?;
	gate.set_read_timeout(Some(RELEASE_LIMIT))?;
	let _ = gate.read(&mut [0]);
	Ok(())
}

fn pump(from: &UnixStream, to: &UnixStream) -> nix::Result<()> {
	let mut data = vec![0; 64 * 1024];
	let mut control = cmsg_space!([RawFd; MAX_FDS]);
	loop {
		let (len, fds) = receive(from, &mut data, &mut control)?;
		if len == 0 {
			return Ok(());
		}
		let raw: Vec<RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
		let mut rights = &[ControlMessage::ScmRights(&raw)][..usize::from(!raw.is_empty())];
		let mut rest = &data[..len];
		while !rest.is_empty() {
			let sent = sendmsg::<()>(
				to.as_raw_fd(),
				&[IoSlice::new(rest)],
				rights,
				MsgFlags::MSG_NOSIGNAL,
				None,
			);
			match sent {
				Ok(sent) => {
					rest = &rest[sent..];
					rights = &[];
				}
				Err(Errno::EINTR) => {}
				Err(e) => return Err(e),
			}
		}
	}
}

fn receive(
	from: &UnixStream,
	data: &mut [u8],
	control: &mut [u8],
) -> nix::Result<(usize, Vec<OwnedFd>)> {
	loop {
		let mut iov = [IoSliceMut::new(data)];
		let flags = MsgFlags::MSG_CMSG_CLOEXEC;
		let message = match recvmsg::<()>(from.as_raw_fd(), &mut iov, Some(control), flags) {
			Err(Errno::EINTR) => continue,
			message => message?,
		};
		let mut fds = Vec::new();
		for control in message.cmsgs()? {
			if let ControlMessageOwned::ScmRights(received) = control {
				fds.extend(
					received
						.into_iter()
						.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
				);
			}
		}
		return Ok((message.bytes, fds));
	}
}
