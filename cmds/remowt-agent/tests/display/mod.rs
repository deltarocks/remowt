use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use flate2::{Decompress, FlushDecompress};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use remowt_ui_prompt::desktop::DesktopPrompter;
use remowt_ui_prompt::{Prompt, Prompter as _};
use tokio::time::timeout;

pub const STEP: Duration = Duration::from_secs(20);
pub const WIDTH: usize = 700;
pub const HEIGHT: usize = 500;
pub const TILE: usize = 64;

pub const DOWN: u32 = 0xd0;
pub const ENTER: u32 = 0x1c;

pub struct Compositor {
	child: Child,
	pub display: String,
	pub dir: tempfile::TempDir,
	pub socket: std::path::PathBuf,
}

impl Compositor {
	pub fn start(show: &[&str]) -> Self {
		let dir = remowt_link_shared::socket::private_dir("remowt-test.").expect("tempdir");
		let socket = dir.path().join("viewers.sock");
		let mut child = Command::new(env!("CARGO_BIN_EXE_remowt-agent"))
			.arg("compositor")
			.args(show)
			.arg(&socket)
			.args(["--size", &format!("{WIDTH}x{HEIGHT}")])
			.env("XDG_RUNTIME_DIR", dir.path())
			.stdout(Stdio::piped())
			.spawn()
			.expect("compositor");
		let mut display = String::new();
		let mut byte = [0];
		let stdout = child.stdout.as_mut().expect("piped");
		while stdout.read(&mut byte).expect("read") == 1 && byte != *b"\n" {
			display.push(char::from(byte[0]));
		}
		Self {
			child,
			display,
			dir,
			socket,
		}
	}
}

impl Drop for Compositor {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

pub struct Viewer {
	stream: UnixStream,
	zlib: Decompress,
	pub pixels: Vec<u32>,
	pub cursors: usize,
	pub relative: Option<bool>,
}

impl Viewer {
	pub fn connect(socket: &Path) -> Self {
		Self::over(UnixStream::connect(socket).expect("connected"))
	}

	pub fn over(mut stream: UnixStream) -> Self {
		stream.set_read_timeout(Some(STEP)).expect("timeout");
		let mut viewer = |send: &[u8], answer: usize| {
			stream.write_all(send).expect("write");
			let mut out = vec![0; answer];
			stream.read_exact(&mut out).expect("read");
			out
		};
		assert_eq!(viewer(b"", 12), b"RFB 003.008\n");
		assert_eq!(viewer(b"RFB 003.008\n", 2), [1, 1]);
		assert_eq!(viewer(&[1], 4), [0; 4]);
		let init = viewer(&[1], 24 + 6);
		assert_eq!(usize::from(u16::from_be_bytes([init[0], init[1]])), WIDTH);
		let mut encodings = vec![2, 0, 0, 3];
		for encoding in [16i32, -239, -258] {
			encodings.extend(encoding.to_be_bytes());
		}
		viewer(&encodings, 0);
		let mut viewer = Self {
			stream,
			zlib: Decompress::new(true),
			pixels: vec![0; WIDTH * HEIGHT],
			cursors: 0,
			relative: None,
		};
		assert_eq!(viewer.update(), 0);
		viewer
	}

	pub fn know_relative(&mut self) {
		let mut encodings = vec![2, 0, 0, 3];
		for encoding in [16i32, -239, -257] {
			encodings.extend(encoding.to_be_bytes());
		}
		self.stream.write_all(&encodings).expect("write");
		self.wait_relative(false);
	}

	pub fn wait_relative(&mut self, relative: bool) {
		while self.relative != Some(relative) {
			self.update();
		}
	}

	pub fn is_quiet(&self, time: Duration) -> bool {
		let mut fds = [PollFd::new(self.stream.as_fd(), PollFlags::POLLIN)];
		let time = PollTimeout::try_from(time).expect("a short time");
		poll(&mut fds, time).expect("polled") == 0
	}

	pub fn request(&mut self, incremental: bool) {
		let mut message = vec![3, u8::from(incremental), 0, 0, 0, 0];
		message.extend((WIDTH as u16).to_be_bytes());
		message.extend((HEIGHT as u16).to_be_bytes());
		self.stream.write_all(&message).expect("write");
	}

	pub fn key(&mut self, scan_code: u32, down: bool) {
		let mut message = vec![255, 0, 0, u8::from(down), 0, 0, 0, 0];
		message.extend(scan_code.to_be_bytes());
		self.stream.write_all(&message).expect("write");
	}

	pub fn tap(&mut self, scan_code: u32) {
		self.key(scan_code, true);
		self.key(scan_code, false);
	}

	pub fn click(&mut self, x: u16, y: u16) {
		for buttons in [0u8, 1, 0] {
			self.point(buttons, x, y);
		}
	}

	pub fn point(&mut self, buttons: u8, x: u16, y: u16) {
		let mut message = vec![5, buttons];
		message.extend(x.to_be_bytes());
		message.extend(y.to_be_bytes());
		self.stream.write_all(&message).expect("write");
	}

	fn read<const N: usize>(&mut self) -> [u8; N] {
		let mut out = [0; N];
		self.stream.read_exact(&mut out).expect("read");
		out
	}

	pub fn update(&mut self) -> usize {
		let [_, _, high, low] = self.read();
		let mut drawn = 0;
		for _ in 0..u16::from_be_bytes([high, low]) {
			let [x, y, width, height] =
				[(); 4].map(|()| usize::from(u16::from_be_bytes(self.read())));
			match i32::from_be_bytes(self.read()) {
				16 => {
					let len = u32::from_be_bytes(self.read()) as usize;
					let mut data = vec![0; len];
					self.stream.read_exact(&mut data).expect("read");
					self.zrle(&data, [x, y, width, height]);
					drawn += width * height;
				}
				-239 => {
					let len = width * height * 4 + width.div_ceil(8) * height;
					let mut data = vec![0; len];
					self.stream.read_exact(&mut data).expect("read");
					self.cursors += 1;
				}
				-258 => {}
				-257 => self.relative = Some(x == 0),
				encoding => panic!("unexpected encoding {encoding}"),
			}
		}
		drawn
	}

	fn zrle(&mut self, data: &[u8], [x, y, width, height]: [usize; 4]) {
		let mut out = Vec::with_capacity(width * height * 4 + 4096);
		self.zlib
			.decompress_vec(data, &mut out, FlushDecompress::Sync)
			.expect("zlib");
		let mut tiles = Tiles(out.into_iter());
		for top in (0..height).step_by(TILE) {
			for left in (0..width).step_by(TILE) {
				let (w, h) = (TILE.min(width - left), TILE.min(height - top));
				let tile = tiles.tile(w, h);
				for (row, line) in tile.chunks(w).enumerate() {
					let at = (y + top + row) * WIDTH + x + left;
					self.pixels[at..at + w].copy_from_slice(line);
				}
			}
		}
		assert_eq!(tiles.0.next(), None);
	}

	pub fn wait_until(&mut self, what: &str, seen: impl Fn(&[u32]) -> bool) {
		let deadline = Instant::now() + STEP;
		while !seen(&self.pixels) {
			assert!(Instant::now() < deadline, "{what}");
			self.request(true);
			self.update();
		}
	}
}

struct Tiles(std::vec::IntoIter<u8>);

impl Tiles {
	fn byte(&mut self) -> u8 {
		self.0.next().expect("enough data")
	}

	fn pixel(&mut self) -> u32 {
		u32::from_le_bytes([self.byte(), self.byte(), self.byte(), 0])
	}

	fn tile(&mut self, width: usize, height: usize) -> Vec<u32> {
		let colours = usize::from(self.byte());
		if colours == 0 {
			return (0..width * height).map(|_| self.pixel()).collect();
		}
		let palette: Vec<u32> = (0..colours).map(|_| self.pixel()).collect();
		let bits = match colours {
			1 => return vec![palette[0]; width * height],
			2 => 1,
			3..=4 => 2,
			5..=16 => 4,
			_ => panic!("unexpected tile {colours}"),
		};
		let mut out = Vec::new();
		for _ in 0..height {
			let row: Vec<u8> = (0..(width * bits).div_ceil(8))
				.map(|_| self.byte())
				.collect();
			out.extend((0..width).map(|x| {
				let shift = 8 - bits * (x % (8 / bits) + 1);
				let index = row[x * bits / 8] >> shift & ((1 << bits) - 1);
				palette[usize::from(index)]
			}));
		}
		out
	}
}

pub const DIALOG: u32 = 0x1f_1f1f;
const SELECTED_BAR: u32 = 0xf7_6707;
const SELECTED_ROW: u32 = 0x2f_2f2f;

pub fn selected_row(pixels: &[u32]) -> Option<usize> {
	let bar = pixels
		.windows(4)
		.position(|pixels| pixels[..2] == [SELECTED_BAR; 2] && pixels[2..].contains(&SELECTED_ROW));
	bar.map(|at| at / WIDTH)
}

pub fn selects(pixels: &[u32]) -> bool {
	selected_row(pixels).is_some()
}

pub fn shows(colour: u32) -> impl Fn(&[u32]) -> bool {
	move |pixels| pixels.contains(&colour)
}

pub fn ask_twice() -> std::thread::JoinHandle<[u32; 2]> {
	std::thread::spawn(|| {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("runtime");
		runtime.block_on(async {
			let prompter = DesktopPrompter::default();
			let prompt = Prompt::new("Sign").message("Allow it?");
			let mut answers = [0; 2];
			for slot in &mut answers {
				let answer = prompter.prompt_enum(&prompt, &["No", "Yes", "Later"]);
				*slot = timeout(STEP, answer)
					.await
					.expect("in time")
					.expect("answered");
			}
			answers
		})
	})
}

pub fn answer_later_then_yes(viewer: &mut Viewer) {
	viewer.wait_until("the prompt is shown", selects);
	let first = selected_row(&viewer.pixels).expect("selected");
	viewer.tap(DOWN);
	viewer.tap(DOWN);
	viewer.wait_until("the selection moved", |pixels| {
		selected_row(pixels).is_some_and(|row| row > first + 40)
	});
	viewer.tap(ENTER);
	viewer.wait_until("the prompt is gone", |pixels| !shows(DIALOG)(pixels));

	viewer.wait_until("the second prompt is shown", selects);
	let top = selected_row(&viewer.pixels).expect("selected");
	viewer.click((WIDTH / 2) as u16, (top + 50) as u16);
	viewer.wait_until("the prompt is gone", |pixels| !shows(DIALOG)(pixels));
}
