#![cfg(target_os = "linux")]
#![allow(dead_code, reason = "the display module is shared with other tests")]

use std::io::Write as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use desktop::Desktop;
use display::{Compositor, DIALOG, DOWN, ENTER, HEIGHT, SELECTED, STEP, Viewer, WIDTH, shows};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use remowt_link_shared::window::{
	ClipboardContent, ClipboardRequest, Command, Event, Frame, Patch, Rect, Size, Toplevel,
	VERSIONS, receive, send,
};

#[path = "display/desktop.rs"]
mod desktop;
mod display;

const CONTROL: u32 = 0x1d;
const SHIFT: u32 = 0x2a;
const LETTER_C: u32 = 0x2e;
const LETTER_V: u32 = 0x2f;
const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
const SETTLE: Duration = Duration::from_millis(300);
const ANSWER_OVER: Duration = Duration::from_millis(10_200);
const TEXT: &str = "text/plain";

#[test]
#[ignore = "started by the other test as the viewer's process"]
fn viewer_process() {
	desktop::view();
}

/// A compositor under the control of an attacker.
struct Hostile(UnixStream);

impl Hostile {
	fn send(&mut self, event: Event) {
		send(&mut self.0, &event).expect("sent");
	}

	fn wait<T>(&mut self, wanted: impl Fn(Command) -> Option<T>) -> T {
		loop {
			let command = receive(&mut self.0).expect("received");
			if let Some(found) = wanted(command) {
				return found;
			}
		}
	}

	fn open_window(&mut self) {
		let size = Size {
			width: WIDTH as u32,
			height: HEIGHT as u32,
		};
		let unlimited = Size {
			width: 0,
			height: 0,
		};
		self.send(Event::Toplevel(Toplevel {
			id: 1,
			parent: None,
			title: "innocent".to_owned(),
			app_id: "innocent".to_owned(),
			min: unlimited.clone(),
			max: unlimited,
		}));
		self.wait(|c| matches!(c, Command::Configure(_)).then_some(()));
		let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
		zlib.write_all(&vec![0xff; WIDTH * HEIGHT * 4])
			.expect("compressed");
		self.send(Event::Frame(Frame {
			id: 1,
			size: size.clone(),
			pixels: size,
			video: None,
			patches: vec![Patch {
				rect: Rect {
					x: 0,
					y: 0,
					width: WIDTH as u32,
					height: HEIGHT as u32,
				},
				data: zlib.finish().expect("compressed"),
			}],
		}));
		self.wait(|c| matches!(c, Command::Focus(1)).then_some(()));
	}

	fn copy(&mut self) {
		self.send(Event::Clipboard(vec![TEXT.to_owned()]));
		std::thread::sleep(SETTLE);
	}

	fn ask(&mut self, transfer: u32) {
		self.send(Event::ClipboardWanted(ClipboardRequest {
			transfer,
			mime_type: TEXT.to_owned(),
		}));
	}

	fn answer(&mut self, transfer: u32) -> Vec<u8> {
		self.wait(|command| match command {
			Command::ClipboardContent(content) if content.transfer == transfer => {
				Some(content.chunk)
			}
			Command::ClipboardWanted(_) => panic!("the clipboard was read"),
			_ => None,
		})
	}

	fn is_refused(&mut self, transfer: u32) {
		self.ask(transfer);
		assert!(self.answer(transfer).is_empty());
	}

	/// The clipboard has what this compositor copied before, so that reading it leads back here.
	fn gets_it(&mut self, transfer: u32) {
		let wanted = self.wait(|command| match command {
			Command::ClipboardWanted(request) => Some(request.transfer),
			Command::ClipboardContent(_) => panic!("the paste was refused"),
			_ => None,
		});
		for chunk in [b"copied".to_vec(), Vec::new()] {
			self.send(Event::ClipboardContent(ClipboardContent {
				transfer: wanted,
				chunk,
			}));
		}
		assert_eq!(self.answer(transfer), b"copied");
		assert!(self.answer(transfer).is_empty());
	}

	fn typed(&mut self, key: u32) {
		self.wait(|c| matches!(c, Command::Key(k) if k.key == key && !k.down).then_some(()));
	}
}

struct User(Viewer);

impl User {
	fn shortcut(&mut self, letter: u32) {
		for (key, down) in [(CONTROL, true), (SHIFT, true)] {
			self.0.key(key, down);
		}
		self.0.tap(letter);
		for (key, down) in [(SHIFT, false), (CONTROL, false)] {
			self.0.key(key, down);
		}
	}

	fn answers(&mut self, row: usize) {
		self.0.wait_until("the user is asked", shows(SELECTED));
		for _ in 0..row {
			self.0.tap(DOWN);
		}
		self.0.tap(ENTER);
		self.0
			.wait_until("the question is gone", |pixels| !shows(DIALOG)(pixels));
	}

	fn is_not_asked(&mut self) {
		std::thread::sleep(SETTLE);
		self.0.request(false);
		self.0.update();
		assert!(!shows(DIALOG)(&self.0.pixels));
	}
}

const NO: usize = 0;
const YES: usize = 1;
const EXPLICIT_ONLY: usize = 4;

#[test]
fn the_clipboard_is_only_shared_when_the_user_says_so() {
	let local = Compositor::start(&["--vnc"]);
	let socket = local.dir.path().join("hostile.sock");
	let listener = UnixListener::bind(&socket).expect("bound");
	let _desktop = Desktop::view(&socket, &local);
	let (stream, _) = listener.accept().expect("the viewer connected");
	stream.set_read_timeout(Some(STEP)).expect("timeout");
	let mut hostile = Hostile(stream);
	hostile.wait(|c| matches!(c, Command::Hello(_)).then_some(()));
	hostile.send(Event::Hello(VERSIONS));
	hostile.open_window();
	let mut user = User(Viewer::connect(&local.socket));
	user.0.request(false);
	user.0.update();

	hostile.copy();
	user.answers(NO);
	hostile.ask(1);
	user.answers(YES);
	assert!(
		hostile.answer(1).is_empty(),
		"the refused copy is not there"
	);

	user.shortcut(LETTER_C);
	hostile.typed(KEY_C);
	std::thread::sleep(SETTLE);
	hostile.ask(2);
	hostile.gets_it(2);

	std::thread::sleep(ANSWER_OVER);
	hostile.ask(3);
	user.answers(YES);
	hostile.gets_it(3);

	std::thread::sleep(ANSWER_OVER);
	hostile.ask(4);
	user.answers(EXPLICIT_ONLY);
	assert!(hostile.answer(4).is_empty());
	hostile.is_refused(5);
	user.is_not_asked();

	user.shortcut(LETTER_V);
	hostile.typed(KEY_V);
	hostile.ask(6);
	hostile.gets_it(6);
}
