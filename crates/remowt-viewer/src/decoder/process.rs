//! The process that decodes. After it started it can only compute, and talk to the viewer.

use std::collections::HashMap;
use std::io::{self, IoSliceMut, Read as _, Write as _};
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;

use nix::libc;
use nix::sys::resource::{Resource, setrlimit};
use nix::sys::socket::{ControlMessageOwned, MsgFlags, UnixAddr, recvmsg};
use remowt_video::Decoder;
use seccompiler::{
	BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
	SeccompRule, TargetArch, apply_filter_all_threads,
};

use super::memory::Memory;
use super::{FAILED, OK, Request};

const ALLOWED: &[libc::c_long] = &[
	libc::SYS_brk,
	libc::SYS_clock_gettime,
	libc::SYS_close,
	libc::SYS_exit,
	libc::SYS_exit_group,
	libc::SYS_futex,
	libc::SYS_getrandom,
	libc::SYS_gettid,
	libc::SYS_madvise,
	libc::SYS_mremap,
	libc::SYS_munmap,
	libc::SYS_read,
	libc::SYS_recvfrom,
	libc::SYS_recvmsg,
	libc::SYS_rseq,
	libc::SYS_rt_sigprocmask,
	libc::SYS_rt_sigreturn,
	libc::SYS_sched_getaffinity,
	libc::SYS_sched_yield,
	libc::SYS_sendto,
	libc::SYS_set_robust_list,
	libc::SYS_sigaltstack,
	libc::SYS_write,
];

fn when(argument: u8, mask: i32, value: i32) -> io::Result<Vec<SeccompRule>> {
	let operator = SeccompCmpOp::MaskedEq(mask as u64);
	let condition =
		SeccompCondition::new(argument, SeccompCmpArgLen::Dword, operator, value as u64)
			.map_err(io::Error::other)?;
	Ok(vec![
		SeccompRule::new(vec![condition]).map_err(io::Error::other)?,
	])
}

fn filter(
	rules: impl IntoIterator<Item = (libc::c_long, Vec<SeccompRule>)>,
	otherwise: SeccompAction,
	matching: SeccompAction,
) -> io::Result<BpfProgram> {
	let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(io::Error::other)?;
	let rules = rules.into_iter().collect();
	SeccompFilter::new(rules, otherwise, matching, arch)
		.and_then(BpfProgram::try_from)
		.map_err(io::Error::other)
}

/// Anything else than computing ends the process.
pub(super) fn lock_in() -> io::Result<()> {
	let mut rules: Vec<_> = ALLOWED.iter().map(|call| (*call, Vec::new())).collect();
	rules.push((libc::SYS_mmap, when(2, libc::PROT_EXEC, 0)?));
	rules.push((libc::SYS_mprotect, when(2, libc::PROT_EXEC, 0)?));
	rules.push((libc::SYS_fcntl, when(1, -1, libc::F_GETFD)?));
	rules.push((libc::SYS_prctl, when(0, -1, libc::PR_SET_NAME)?));
	let thread = libc::CLONE_THREAD | libc::CLONE_VM;
	rules.push((libc::SYS_clone, when(0, thread, thread)?));
	rules.push((libc::SYS_clone3, Vec::new()));
	let computing = filter(rules, SeccompAction::KillProcess, SeccompAction::Allow)?;

	// What clone3 is asked for can't be checked. Without it, threads are made with clone.
	let missing = SeccompAction::Errno(libc::ENOSYS as u32);
	let checkable = filter(
		[(libc::SYS_clone3, Vec::new())],
		SeccompAction::Allow,
		missing,
	)?;

	apply_filter_all_threads(&checkable).map_err(io::Error::other)?;
	apply_filter_all_threads(&computing).map_err(io::Error::other)
}

fn let_go_of_everything_else() -> io::Result<()> {
	std::env::set_current_dir("/")?;
	setrlimit(Resource::RLIMIT_CORE, 0, 0)?;
	// SAFETY: nothing in this process has files of its own yet, and the call has no pointers.
	let failed = unsafe {
		libc::close_range(3, libc::c_uint::MAX, 0) != 0
			|| libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0
	};
	if failed {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

/// Decodes for the viewer at the other end of stdin until it leaves.
pub(super) fn serve() -> io::Result<()> {
	remowt_video::threads();
	// With the first thread, libc sets up signals, which isn't allowed later.
	std::thread::spawn(|| {})
		.join()
		.map_err(|_| io::ErrorKind::Other)?;
	let_go_of_everything_else()?;
	// SAFETY: this process was started for this, and uses stdin nowhere else.
	let stream = unsafe { UnixStream::from_raw_fd(0) };
	lock_in()?;
	decode_for(&stream)
}

fn receive(stream: &UnixStream) -> io::Result<Option<(Request, Option<OwnedFd>)>> {
	use std::os::fd::AsRawFd as _;

	let mut bytes = [0; Request::LEN];
	let mut control = nix::cmsg_space!([std::os::fd::RawFd; 1]);
	let flags = MsgFlags::MSG_WAITALL | MsgFlags::MSG_CMSG_CLOEXEC;
	let mut parts = [IoSliceMut::new(&mut bytes)];
	let message = recvmsg::<UnixAddr>(stream.as_raw_fd(), &mut parts, Some(&mut control), flags)?;
	let length = message.bytes;
	let mut file = None;
	for control in message.cmsgs()? {
		if let ControlMessageOwned::ScmRights(files) = control {
			for received in files {
				// SAFETY: it was just received, and belongs to nobody else.
				file = Some(unsafe { OwnedFd::from_raw_fd(received) });
			}
		}
	}
	match length {
		0 => Ok(None),
		Request::LEN => Ok(Some((Request::from_bytes(bytes)?, file))),
		_ => Err(io::ErrorKind::UnexpectedEof.into()),
	}
}

fn decode_for(mut stream: &UnixStream) -> io::Result<()> {
	let mut videos: HashMap<u32, (Decoder, Memory)> = HashMap::new();
	let mut data = Vec::new();
	while let Some((request, file)) = receive(stream)? {
		let done = match request {
			Request::Start { id, width, height } => {
				let file = file.ok_or(io::ErrorKind::InvalidInput)?;
				let memory = Memory::map(&file, width, height)?;
				let decoder = Decoder::new(width, height);
				decoder
					.map(|decoder| drop(videos.insert(id, (decoder, memory))))
					.is_ok()
			}
			Request::Decode { id, picture, len } => {
				data.resize(len as usize, 0);
				stream.read_exact(&mut data)?;
				let (decoder, memory) = videos.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
				let (first, len) = memory.picture(picture as usize);
				// SAFETY: the viewer only names a picture that it doesn't read.
				let pixels = unsafe { std::slice::from_raw_parts_mut(first, len) };
				decoder.decode(&data, pixels).is_ok()
			}
			Request::Stop { id } => {
				videos.remove(&id);
				true
			}
		};
		stream.write_all(&[if done { OK } else { FAILED }])?;
	}
	Ok(())
}
