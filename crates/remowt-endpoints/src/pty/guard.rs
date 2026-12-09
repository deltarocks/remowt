use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::libc;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::prctl;
use nix::sys::resource::{Resource, setrlimit};
use nix::sys::signal::{
	SigHandler, SigSet, SigmaskHow, Signal, kill, killpg, raise, signal, sigprocmask,
};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, setsid};

const STOPPING: [Signal; 3] = [Signal::SIGTERM, Signal::SIGHUP, Signal::SIGINT];

pub fn guard(tty: RawFd, command: Vec<OsString>) -> ! {
	match run(tty, command) {
		Ok(status) => exit_like(status),
		Err(e) => {
			eprintln!("pty-guard: {e}");
			std::process::exit(1)
		}
	}
}

fn run(tty: RawFd, command: Vec<OsString>) -> io::Result<WaitStatus> {
	let tty = unsafe { OwnedFd::from_raw_fd(tty) };
	fcntl(&tty, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
	setsid()?;
	prctl::set_child_subreaper(true)?;
	let mut mask = SigSet::empty();
	mask.add(Signal::SIGCHLD);
	for stopping in STOPPING {
		mask.add(stopping);
	}
	sigprocmask(SigmaskHow::SIG_BLOCK, Some(&mask), None)?;
	let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)?;

	let Some((program, args)) = command.split_first() else {
		return Err(io::Error::other("no program to run"));
	};
	let shell = match spawn_shell(&tty, program, args) {
		Ok(shell) => shell,
		Err(e) => {
			report(&format!("{}: {e}", program.to_string_lossy()))?;
			std::process::exit(127);
		}
	};
	report("")?;
	drop(tty);

	let mut status = watch(shell, &signals)?;
	end_tree(shell, &mut status);
	status.ok_or_else(|| io::Error::other("the shell was not reaped"))
}

fn spawn_shell(tty: &OwnedFd, program: &OsString, args: &[OsString]) -> io::Result<Pid> {
	let mut command = Command::new(program);
	command
		.args(args)
		.stdin(Stdio::from(tty.try_clone()?))
		.stdout(Stdio::from(tty.try_clone()?))
		.stderr(Stdio::from(tty.try_clone()?));
	unsafe {
		command.pre_exec(|| {
			setsid()?;
			if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
				return Err(io::Error::last_os_error());
			}
			signal(Signal::SIGPIPE, SigHandler::SigDfl)?;
			sigprocmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None)?;
			Ok(())
		});
	}
	let child = command.spawn()?;
	Ok(Pid::from_raw(child.id() as i32))
}

fn report(message: &str) -> io::Result<()> {
	let mut out = unsafe { File::from_raw_fd(1) };
	let written = out.write_all(message.as_bytes());
	let null = OpenOptions::new().write(true).open("/dev/null")?;
	if unsafe { libc::dup2(null.as_raw_fd(), 1) } < 0 {
		return Err(io::Error::last_os_error());
	}
	std::mem::forget(out);
	written
}

fn watch(shell: Pid, signals: &SignalFd) -> io::Result<Option<WaitStatus>> {
	let control = io::stdin();
	loop {
		let mut fds = [
			PollFd::new(control.as_fd(), PollFlags::POLLIN),
			PollFd::new(signals.as_fd(), PollFlags::POLLIN),
		];
		match poll(&mut fds, PollTimeout::NONE) {
			Ok(_) => {}
			Err(Errno::EINTR) => continue,
			Err(e) => return Err(e.into()),
		}
		if fds[0].revents().is_some_and(|events| !events.is_empty()) {
			return Ok(None);
		}
		while let Some(info) = signals.read_signal()? {
			if STOPPING.iter().any(|s| *s as u32 == info.ssi_signo) {
				return Ok(None);
			}
		}
		if let Some(status) = reaped(shell)? {
			return Ok(Some(status));
		}
	}
}

fn reaped(shell: Pid) -> io::Result<Option<WaitStatus>> {
	loop {
		match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
			Ok(WaitStatus::StillAlive) | Err(Errno::ECHILD) => return Ok(None),
			Ok(status) if status.pid() == Some(shell) => return Ok(Some(status)),
			Ok(_) | Err(Errno::EINTR) => {}
			Err(e) => return Err(e.into()),
		}
	}
}

fn end_tree(shell: Pid, status: &mut Option<WaitStatus>) {
	loop {
		match children() {
			Ok(children) => {
				for child in children {
					let _ = kill(child, Signal::SIGKILL);
				}
			}
			Err(e) => {
				eprintln!(
					"pty-guard: listing the shell's processes failed, ending its group only: {e}"
				);
				let _ = killpg(shell, Signal::SIGKILL);
				if status.is_none() {
					*status = waitpid(shell, None).ok();
				}
				return;
			}
		}
		match waitpid(None, None) {
			Ok(reaped) if reaped.pid() == Some(shell) => *status = Some(reaped),
			Ok(_) | Err(Errno::EINTR) => {}
			Err(_) => return,
		}
	}
}

fn children() -> io::Result<Vec<Pid>> {
	let mut children = Vec::new();
	for task in std::fs::read_dir("/proc/self/task")? {
		let listed = std::fs::read_to_string(task?.path().join("children"))?;
		for pid in listed.split_whitespace() {
			let pid = pid
				.parse()
				.map_err(|_| io::Error::other(format!("bad pid {pid:?} in /proc")))?;
			children.push(Pid::from_raw(pid));
		}
	}
	Ok(children)
}

fn exit_like(status: WaitStatus) -> ! {
	match status {
		WaitStatus::Exited(_, code) => std::process::exit(code),
		WaitStatus::Signaled(_, ended, _) => {
			let _ = setrlimit(Resource::RLIMIT_CORE, 0, 0);
			let _ = unsafe { signal(ended, SigHandler::SigDfl) };
			let mut unblocked = SigSet::empty();
			unblocked.add(ended);
			let _ = sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&unblocked), None);
			let _ = raise(ended);
			std::process::exit(128 + ended as i32)
		}
		_ => std::process::exit(1),
	}
}
