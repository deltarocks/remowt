use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
use nix::unistd::{Pid, getpgid, setsid};

const STOPPING: [Signal; 3] = [Signal::SIGTERM, Signal::SIGHUP, Signal::SIGINT];
const HANG_UP: [Signal; 2] = [Signal::SIGHUP, Signal::SIGCONT];
const GRACE: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(100);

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
	if let Err(e) = hang_up(shell, &signals, &mut status) {
		eprintln!("pty-guard: waiting for the shell's processes to end failed: {e}");
	}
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
			signal(Signal::SIGHUP, SigHandler::SigDfl)?;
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

fn hang_up(shell: Pid, signals: &SignalFd, status: &mut Option<WaitStatus>) -> io::Result<()> {
	let deadline = Instant::now() + GRACE;
	let mut told = HashSet::new();
	let told_group = status.is_none().then_some(shell);
	if let Some(group) = told_group {
		for signal in HANG_UP {
			let _ = killpg(group, signal);
		}
	}
	loop {
		loop {
			match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
				Ok(WaitStatus::StillAlive) => break,
				Ok(reaped) => {
					if let Some(pid) = reaped.pid() {
						told.remove(&pid);
						if pid == shell {
							*status = Some(reaped);
						}
					}
				}
				Err(Errno::EINTR) => {}
				Err(Errno::ECHILD) => return Ok(()),
				Err(e) => return Err(e.into()),
			}
		}
		for child in children().unwrap_or_default() {
			if told.insert(child)
				&& (told_group.is_none() || getpgid(Some(child)).ok() != told_group)
			{
				for signal in HANG_UP {
					let _ = kill(child, signal);
				}
			}
		}
		let left = deadline.saturating_duration_since(Instant::now());
		if left.is_zero() {
			return Ok(());
		}
		let mut fds = [PollFd::new(signals.as_fd(), PollFlags::POLLIN)];
		let tick = PollTimeout::try_from(left.min(TICK)).map_err(io::Error::other)?;
		match poll(&mut fds, tick) {
			Ok(_) | Err(Errno::EINTR) => {}
			Err(e) => return Err(e.into()),
		}
		while signals.read_signal()?.is_some() {}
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
	match listed_children() {
		Err(e) if e.kind() == io::ErrorKind::NotFound => children_by_parent(),
		listed => listed,
	}
}

fn children_by_parent() -> io::Result<Vec<Pid>> {
	let own = std::process::id();
	let mut children = Vec::new();
	for entry in std::fs::read_dir("/proc")? {
		let entry = entry?;
		let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
			continue;
		};
		let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
			continue;
		};
		if parent(&String::from_utf8_lossy(&stat)) == Some(own) {
			children.push(Pid::from_raw(pid));
		}
	}
	Ok(children)
}

fn parent(stat: &str) -> Option<u32> {
	let (_, after_name) = stat.rsplit_once(')')?;
	after_name.split_whitespace().nth(1)?.parse().ok()
}

fn listed_children() -> io::Result<Vec<Pid>> {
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

#[cfg(test)]
mod tests {
	use std::process::{Command, Stdio};

	use nix::unistd::Pid;

	use super::{children_by_parent, parent};

	#[test]
	fn children_are_found_by_their_parent() {
		let mut child = Command::new("cat")
			.stdin(Stdio::piped())
			.stdout(Stdio::null())
			.spawn()
			.expect("started");
		let pid = Pid::from_raw(child.id() as i32);
		let found = children_by_parent().expect("listed");
		drop(child.stdin.take());
		child.wait().expect("ended");
		assert!(found.contains(&pid));
		assert!(!children_by_parent().expect("listed").contains(&pid));
	}

	#[test]
	fn the_name_of_a_program_does_not_hide_its_parent() {
		assert_eq!(parent("12 (a) b) S 34 12 12 0"), Some(34));
		assert_eq!(parent("12"), None);
	}
}
