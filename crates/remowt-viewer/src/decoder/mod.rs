//! Decodes videos in a process of its own, since they come from the host, which may send anything,
//! and are read by a library in C.

use std::io::{self, IoSlice, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};

use self::memory::{Memory, PICTURES};

mod memory;
mod process;

const ARGUMENT: &str = "decode-video";
/// A picture takes milliseconds.
const PATIENCE: Duration = Duration::from_secs(5);
const OK: u8 = 0;
const FAILED: u8 = 1;

/// Starts the running program again as a decoder, for which its `main` has to call
/// [`serve_if_asked`].
#[must_use]
pub fn command() -> Command {
	let mut command = Command::new("/proc/self/exe");
	command.arg(ARGUMENT);
	command
}

/// Has to be called first in `main`, before other threads. Doesn't return in a decoder.
pub fn serve_if_asked() {
	let mut arguments = std::env::args_os().skip(1);
	if arguments
		.next()
		.is_some_and(|argument| argument == ARGUMENT)
	{
		serve();
	}
}

/// Decodes for the viewer at the other end of stdin, and ends the process with it.
pub fn serve() -> ! {
	std::process::exit(i32::from(process::serve().is_err()))
}

enum Request {
	Start { id: u32, width: u32, height: u32 },
	Decode { id: u32, picture: u32, len: u32 },
	Stop { id: u32 },
}

impl Request {
	const LEN: usize = 16;

	fn to_bytes(&self) -> [u8; Self::LEN] {
		let words = match *self {
			Self::Start { id, width, height } => [0, id, width, height],
			Self::Decode { id, picture, len } => [1, id, picture, len],
			Self::Stop { id } => [2, id, 0, 0],
		};
		let mut bytes = [0; Self::LEN];
		for (to, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
			*to = word.to_le_bytes();
		}
		bytes
	}

	fn from_bytes(bytes: [u8; Self::LEN]) -> io::Result<Self> {
		let word = |at: usize| u32::from_le_bytes(bytes.as_chunks::<4>().0[at]);
		let (id, a, b) = (word(1), word(2), word(3));
		match word(0) {
			0 => Ok(Self::Start {
				id,
				width: a,
				height: b,
			}),
			1 => Ok(Self::Decode {
				id,
				picture: a,
				len: b,
			}),
			2 => Ok(Self::Stop { id }),
			_ => Err(io::ErrorKind::InvalidData.into()),
		}
	}
}

/// A picture that was decoded, until it is dropped.
pub(crate) struct Picture {
	memory: Arc<Memory>,
	index: usize,
	_in_use: Arc<()>,
}

impl Picture {
	/// Copies a row, of as many pixels as `to` has.
	///
	/// # Panics
	///
	/// If the picture has no such row.
	pub(crate) fn copy_row(&self, row: usize, to: &mut [u32]) {
		let (first, len) = self.memory.picture(self.index);
		let at = row * to.len();
		assert!(at + to.len() <= len);
		// SAFETY: the row lies in the picture. A decoder that is under control of the host can
		// write to it meanwhile, which gives other colours. Any bits are a colour.
		unsafe { std::ptr::copy_nonoverlapping(first.add(at), to.as_mut_ptr(), to.len()) };
	}
}

/// One video, whose decoder is in the other process.
pub(crate) struct Video {
	id: u32,
	memory: Arc<Memory>,
	in_use: [Arc<()>; PICTURES],
}

pub(crate) struct Process {
	child: Child,
	stream: UnixStream,
}

impl Process {
	pub(crate) fn start(command: &mut Command) -> io::Result<Self> {
		let (stream, theirs) = UnixStream::pair()?;
		stream.set_read_timeout(Some(PATIENCE))?;
		stream.set_write_timeout(Some(PATIENCE))?;
		let child = command
			.env_clear()
			.stdin(Stdio::from(OwnedFd::from(theirs)))
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()?;
		Ok(Self { child, stream })
	}

	fn answered(&mut self) -> io::Result<()> {
		let mut answer = [FAILED];
		self.stream.read_exact(&mut answer)?;
		match answer {
			[OK] => Ok(()),
			_ => Err(io::ErrorKind::InvalidData.into()),
		}
	}

	/// Starts a video in place of the one with the same number.
	pub(crate) fn open(&mut self, id: u32, width: u32, height: u32) -> io::Result<Video> {
		let (memory, file) = Memory::new(width, height)?;
		let request = Request::Start { id, width, height }.to_bytes();
		let files = [file.as_raw_fd()];
		let sent = sendmsg::<()>(
			self.stream.as_raw_fd(),
			&[IoSlice::new(&request)],
			&[ControlMessage::ScmRights(&files)],
			MsgFlags::MSG_NOSIGNAL,
			None,
		)?;
		if sent != request.len() {
			return Err(io::ErrorKind::WriteZero.into());
		}
		self.answered()?;
		Ok(Video {
			id,
			memory: Arc::new(memory),
			in_use: Default::default(),
		})
	}

	pub(crate) fn decode(&mut self, video: &Video, data: &[u8]) -> io::Result<Picture> {
		let free = |in_use: &Arc<()>| Arc::strong_count(in_use) == 1;
		let index = video
			.in_use
			.iter()
			.position(free)
			.ok_or_else(|| io::Error::other("the host sends more pictures than it may"))?;
		let request = Request::Decode {
			id: video.id,
			picture: index as u32,
			len: u32::try_from(data.len()).map_err(io::Error::other)?,
		};
		self.stream.write_all(&request.to_bytes())?;
		self.stream.write_all(data)?;
		self.answered()?;
		Ok(Picture {
			memory: video.memory.clone(),
			index,
			_in_use: video.in_use[index].clone(),
		})
	}

	pub(crate) fn close(&mut self, video: &Video) -> io::Result<()> {
		self.stream
			.write_all(&Request::Stop { id: video.id }.to_bytes())?;
		self.answered()
	}
}

impl Drop for Process {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

#[cfg(test)]
mod tests {
	use std::io::Read as _;
	use std::os::unix::process::ExitStatusExt as _;
	use std::process::Command;
	use std::time::Duration;

	use nix::libc;
	use remowt_video::Encoder;

	use super::{PICTURES, Process, process};

	const WIDTH: u32 = 320;
	const HEIGHT: u32 = 180;

	fn command(test: &str) -> Command {
		let mut command = Command::new("/proc/self/exe");
		command.args(["--ignored", "--exact", &format!("decoder::tests::{test}")]);
		command
	}

	/// `REMOWT_TEST_DECODER` names another program to test, such as an installed `remowt-ssh`. What
	/// it asks of the system depends on how it was built.
	fn decoder() -> Command {
		match std::env::var_os("REMOWT_TEST_DECODER") {
			Some(program) => {
				let mut command = Command::new(program);
				command.arg(super::ARGUMENT);
				command
			}
			None => command("decoder_process"),
		}
	}

	#[test]
	#[ignore = "started by other tests as the decoder"]
	fn decoder_process() {
		super::serve();
	}

	#[test]
	#[ignore = "started by another test as a decoder that does nothing"]
	fn idle_process() {
		process::lock_in().expect("locked in");
		std::thread::spawn(|| {}).join().expect("a thread");
		std::process::exit(0);
	}

	#[test]
	#[ignore = "started by another test as a decoder under control of the host"]
	fn file_opening_process() {
		process::lock_in().expect("locked in");
		let _ = std::fs::File::open("/etc/passwd");
		std::process::exit(0);
	}

	#[test]
	#[ignore = "started by another test as a decoder under control of the host"]
	fn program_starting_process() {
		process::lock_in().expect("locked in");
		let _ = Command::new("/bin/sh").spawn();
		std::process::exit(0);
	}

	#[test]
	#[ignore = "started by another test as a decoder under control of the host"]
	fn connecting_process() {
		process::lock_in().expect("locked in");
		let _ = std::net::TcpStream::connect("127.0.0.1:1");
		std::process::exit(0);
	}

	fn video(pictures: u32) -> Vec<Vec<u8>> {
		let mut encoder = Encoder::new(WIDTH, HEIGHT, 4000).expect("encoder");
		(0..pictures)
			.map(|at| {
				let pixels: Vec<u32> = (0..WIDTH * HEIGHT)
					.map(|i| 0xff00_0000 | ((i % WIDTH + at * 3) % 256 * 0x01_0101))
					.collect();
				let lasts = Duration::from_millis(16);
				encoder.encode(&pixels, 4000, lasts).expect("encoded")
			})
			.collect()
	}

	#[test]
	fn pictures_come_from_the_other_process() {
		let mut decoder = Process::start(&mut decoder()).expect("started");
		let opened = decoder.open(7, WIDTH, HEIGHT).expect("opened");
		let mut row = vec![0; WIDTH as usize];
		for (at, data) in (0..).zip(video(30)) {
			let picture = decoder.decode(&opened, &data).expect("decoded");
			picture.copy_row(HEIGHT as usize - 1, &mut row);
			for (x, pixel) in (0..).zip(&row) {
				let wanted: u32 = (x + at * 3) % 256;
				let edge = !(12..244).contains(&wanted);
				assert!(edge || (pixel & 0xff).abs_diff(wanted) < 16, "{at}, {x}");
			}
		}
		decoder.close(&opened).expect("closed");
		decoder.open(7, 640, 480).expect("opened again");
	}

	#[test]
	fn a_picture_stays_until_it_is_dropped() {
		let mut decoder = Process::start(&mut decoder()).expect("started");
		let opened = decoder.open(1, WIDTH, HEIGHT).expect("opened");
		let video = video(PICTURES as u32 + 2);
		let mut kept = Vec::new();
		let rows = |picture: &super::Picture| {
			let mut row = vec![0; WIDTH as usize];
			picture.copy_row(0, &mut row);
			row
		};
		for data in &video[..PICTURES] {
			let picture = decoder.decode(&opened, data).expect("decoded");
			kept.push((rows(&picture), picture));
		}
		for (row, picture) in &kept {
			assert!(*row == rows(picture));
		}
		assert!(decoder.decode(&opened, &video[PICTURES]).is_err());
		kept.pop();
		decoder.decode(&opened, &video[PICTURES]).expect("decoded");
	}

	#[test]
	fn a_broken_video_is_an_error() {
		let mut decoder = Process::start(&mut decoder()).expect("started");
		let opened = decoder.open(1, WIDTH, HEIGHT).expect("opened");
		assert!(decoder.decode(&opened, b"no video").is_err());
	}

	#[test]
	fn a_decoder_that_ends_is_an_error() {
		let mut decoder = Process::start(&mut decoder()).expect("started");
		let opened = decoder.open(1, WIDTH, HEIGHT).expect("opened");
		decoder.child.kill().expect("killed");
		assert!(decoder.decode(&opened, &video(1)[0]).is_err());
	}

	#[test]
	fn a_decoder_can_only_compute() {
		let mut idle = Process::start(&mut command("idle_process")).expect("started");
		assert!(idle.child.wait().expect("ended").success());
		for test in [
			"file_opening_process",
			"program_starting_process",
			"connecting_process",
		] {
			let mut decoder = Process::start(&mut command(test)).expect("started");
			let ended = decoder.child.wait().expect("ended");
			assert_eq!(ended.signal(), Some(libc::SIGSYS), "{test}: {ended:?}");
			assert_eq!(decoder.stream.read(&mut [0]).expect("closed"), 0);
		}
	}
}
