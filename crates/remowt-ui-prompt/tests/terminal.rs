#![cfg(unix)]

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use bifrostlink::Rpc;
use nix::libc;
use nix::pty::{Winsize, openpty};
use nix::sys::signal::{Signal, kill};
use nix::sys::termios::tcgetattr;
use nix::unistd::{Pid, setsid};
use remowt_link_shared::generated::remowt::prompt::InputFailed;
use remowt_link_shared::{Address, BifConfig, gateway};
use remowt_ui_prompt::auto::AutoPrompter;
use remowt_ui_prompt::bifrost::serve_prompts;
use remowt_ui_prompt::{Error, Prompt, Prompter, Result};

const STEP: Duration = Duration::from_secs(20);
const SECRET: &str = "hunter2";
const LONG: &str = "REMOWT_TEST_LONG_PROMPT";

#[tokio::test]
#[ignore = "started by the other tests, in a terminal of its own"]
async fn asks() {
	let prompter = AutoPrompter::with_terminal().await;
	if std::env::var_os(LONG).is_some() {
		let prompt = Prompt::new("Run").message("Allow this command?").detail(
			"Command",
			format!("start {}THE-END", "argument ".repeat(600)),
		);
		let answer = prompter.prompt_radio(&prompt).await;
		println!("answer: {answer:?}");
		return;
	}
	let answer = prompter.prompt_text(&Prompt::new("Password"), false).await;
	println!("answer: {answer:?}");
}

struct Asked {
	child: Child,
	terminal: File,
	shown: Receiver<Vec<u8>>,
	seen: String,
	before: libc::termios,
	keep_open: OwnedFd,
}

impl Asked {
	fn start(socket: Option<&Path>) -> Self {
		Self::start_with(socket, false)
	}

	fn start_with(socket: Option<&Path>, long: bool) -> Self {
		let size = Winsize {
			ws_row: 24,
			ws_col: 80,
			ws_xpixel: 0,
			ws_ypixel: 0,
		};
		let pty = openpty(&size, None).expect("a pty");
		let before = tcgetattr(&pty.slave).expect("termios").into();
		let mut command = Command::new(std::env::current_exe().expect("test binary"));
		command
			.args(["--exact", "asks", "--ignored", "--nocapture"])
			.env("TERM", "xterm")
			.env_remove("REMOWT_PROMPT")
			.env_remove("WAYLAND_DISPLAY")
			.env_remove("WAYLAND_SOCKET")
			.env_remove(gateway::SOCKET_ENV)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(pty.slave.try_clone().expect("clone"));
		if let Some(socket) = socket {
			command.env(gateway::SOCKET_ENV, socket);
		}
		if long {
			command.env(LONG, "1");
		}
		// SAFETY: only makes system calls.
		unsafe {
			command.pre_exec(|| {
				setsid()?;
				if libc::ioctl(2, libc::TIOCSCTTY, 0) != 0 {
					return Err(std::io::Error::last_os_error());
				}
				Ok(())
			});
		}
		let child = command.spawn().expect("the test binary starts");
		let terminal = File::from(pty.master);
		let mut reader = terminal.try_clone().expect("clone");
		let (tx, shown) = channel();
		std::thread::spawn(move || {
			let mut buf = [0; 4096];
			while let Ok(read @ 1..) = reader.read(&mut buf) {
				if tx.send(buf[..read].to_vec()).is_err() {
					break;
				}
			}
		});
		Self {
			child,
			terminal,
			shown,
			seen: String::new(),
			before,
			keep_open: pty.slave,
		}
	}

	fn wait_for(&mut self, text: &str) {
		while !self.seen.contains(text) {
			let more = self.shown.recv_timeout(STEP);
			let more = more.unwrap_or_else(|e| panic!("no {text:?} in {:?}: {e}", self.seen));
			self.seen.push_str(&String::from_utf8_lossy(&more));
		}
	}

	fn end(mut self) -> (String, String) {
		self.child.wait().expect("the child ends");
		while let Ok(more) = self.shown.recv_timeout(Duration::from_millis(100)) {
			self.seen.push_str(&String::from_utf8_lossy(&more));
		}
		let after: libc::termios = tcgetattr(&self.keep_open).expect("termios").into();
		assert_eq!(after.c_lflag, self.before.c_lflag);
		assert_eq!(after.c_iflag, self.before.c_iflag);
		// SAFETY: the ioctl fills a winsize.
		let rows = unsafe {
			let mut size: Winsize = std::mem::zeroed();
			libc::ioctl(self.terminal.as_raw_fd(), libc::TIOCGWINSZ, &mut size);
			size.ws_row
		};
		assert_eq!(rows, 24);
		let mut answer = String::new();
		let mut stdout = self.child.stdout.take().expect("piped");
		stdout.read_to_string(&mut answer).expect("stdout");
		(self.seen, answer)
	}
}

#[test]
fn a_password_is_answered_but_never_shown() {
	let mut asked = Asked::start(None);
	asked.wait_for("Password");
	write!(asked.terminal, "{SECRET}").expect("typed");
	asked.wait_for(&"\u{2022}".repeat(SECRET.len()));
	asked.terminal.write_all(b"\r").expect("typed");
	let (seen, answer) = asked.end();
	assert!(
		answer.contains(&format!("answer: Ok({SECRET:?})")),
		"{answer}"
	);
	assert!(!seen.contains(SECRET));
	assert!(seen.contains("\x1b[?2004l\x1b[?25h"), "{seen:?}");
}

#[test]
fn a_long_command_is_confirmed_only_after_its_end_was_shown() {
	let mut asked = Asked::start_with(None, true);
	asked.wait_for("PgDn");
	assert!(!asked.seen.contains("THE-END"));
	asked.terminal.write_all(b"\x1b[B").expect("typed");
	for _ in 0..20 {
		asked.terminal.write_all(b"\r").expect("typed");
	}
	std::thread::sleep(Duration::from_millis(500));
	assert!(asked.child.try_wait().expect("status").is_none());
	for _ in 0..100 {
		asked.terminal.write_all(b"\x1b[6~").expect("typed");
	}
	asked.wait_for("THE-END");
	std::thread::sleep(Duration::from_millis(300));
	asked.terminal.write_all(b"\r").expect("typed");
	let (_, answer) = asked.end();
	assert!(answer.contains("answer: Ok(true)"), "{answer}");
}

#[test]
fn a_killed_process_restores_the_terminal() {
	let mut asked = Asked::start(None);
	asked.wait_for("Password");
	let pid = Pid::from_raw(asked.child.id().cast_signed());
	kill(pid, Signal::SIGTERM).expect("killed");
	let (seen, answer) = asked.end();
	assert!(!answer.contains("answer"), "{answer}");
	assert!(seen.contains("\x1b[?2004l\x1b[?25h"), "{seen:?}");
}

struct Office(bool);

impl Prompter for Office {
	async fn prompt_enum(&self, _: &Prompt, _: &[&str]) -> Result<u32> {
		unreachable!("nobody asks this")
	}
	async fn prompt_text(&self, _: &Prompt, _: bool) -> Result<String> {
		if self.0 {
			return Ok("from the office".to_owned());
		}
		Err(Error::InputFailed(InputFailed {
			message: "nobody is there".to_owned(),
		}))
	}
	async fn display_text(&self, _: &Prompt, _: bool) -> Result<()> {
		unreachable!("nobody asks this")
	}
}

async fn office(answers: bool) -> (tempfile::TempDir, std::path::PathBuf) {
	let dir = remowt_link_shared::socket::private_dir("remowt-test.").expect("tempdir");
	let socket = dir.path().join("office.sock");
	let rpc = Rpc::<BifConfig>::new(Address::User);
	serve_prompts(&rpc, Office(answers));
	gateway::serve(rpc, &socket).await.expect("served");
	(dir, socket)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_is_asked_before_the_terminal() {
	let (_dir, socket) = office(true).await;
	let (seen, answer) = Asked::start(Some(&socket)).end();
	assert!(answer.contains("from the office"), "{answer}");
	assert_eq!(seen, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_terminal_asks_when_the_agent_cannot() {
	let (_dir, socket) = office(false).await;
	let mut asked = Asked::start(Some(&socket));
	asked.wait_for("Password");
	asked.terminal.write_all(b"typed\r").expect("typed");
	let (_, answer) = asked.end();
	assert!(answer.contains("typed"), "{answer}");
}
