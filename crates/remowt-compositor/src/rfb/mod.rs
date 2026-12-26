use std::collections::BTreeSet;
use std::io::{self, BufReader, Read, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smithay::reexports::calloop::channel::Sender as EventSender;
use tracing::debug;

use self::encode::{Encoder, PixelFormat};
pub use self::pixels::{Cursor, Rect};
use crate::socket::{Socket, listen as listen_on};

mod encode;
mod keys;
mod pixels;

const VERSION: &[u8; 12] = b"RFB 003.008\n";
const SECURITY_NONE: u8 = 1;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CUT_TEXT: u64 = 1 << 20;

const ZRLE: i32 = 16;
const CURSOR: i32 = -239;
const QEMU_KEYS: i32 = -258;
const QEMU_POINTER: i32 = -257;
const NOT_MOVED: u16 = 0x7fff;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewerId(u64);

pub struct Update {
	pub rects: Vec<(Rect, Vec<u32>)>,
	pub cursor: Option<Arc<Cursor>>,
}

pub enum ToViewer {
	Update(Update),
	AcceptScanCodes,
	Relative(bool),
}

pub enum FromViewer {
	Joined(Sender<ToViewer>),
	Left {
		held_keys: Vec<u32>,
		buttons: u8,
	},
	WantsFrame {
		whole: bool,
	},
	KnowsRelative,
	Key {
		key: u32,
		down: bool,
	},
	Pointer {
		x: u16,
		y: u16,
		before: u8,
		buttons: u8,
	},
}

pub fn relative(x: u16, y: u16) -> Option<(f64, f64)> {
	let moved = |value: u16| f64::from(value) - f64::from(NOT_MOVED);
	let far = NOT_MOVED / 2;
	(x > far && y > far).then(|| (moved(x), moved(y)))
}

type Events = EventSender<(ViewerId, FromViewer)>;

#[derive(Clone, Copy)]
struct Settings {
	format: PixelFormat,
	zrle: bool,
	cursor: bool,
}

pub fn listen(path: &Path, size: (u16, u16), events: Events) -> io::Result<Socket> {
	static NEXT: AtomicU64 = AtomicU64::new(0);
	listen_on(path, move |stream| {
		let id = ViewerId(NEXT.fetch_add(1, Ordering::Relaxed));
		let events = events.clone();
		std::thread::spawn(move || {
			if let Err(e) = serve(stream, id, size, &events) {
				debug!(?id, "viewer left: {e}");
			}
		});
	})
}

fn read<const N: usize>(from: &mut impl Read) -> io::Result<[u8; N]> {
	let mut out = [0; N];
	from.read_exact(&mut out)?;
	Ok(out)
}

fn skip(from: &mut impl Read, len: u64) -> io::Result<()> {
	let skipped = io::copy(&mut from.take(len), &mut io::sink())?;
	if skipped == len {
		Ok(())
	} else {
		Err(io::ErrorKind::UnexpectedEof.into())
	}
}

fn invalid(message: impl Into<String>) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn handshake(stream: &mut UnixStream, size: (u16, u16)) -> io::Result<()> {
	stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
	stream.write_all(VERSION)?;
	if &read::<12>(stream)? != VERSION {
		return Err(invalid("unsupported protocol version"));
	}
	stream.write_all(&[1, SECURITY_NONE])?;
	if read::<1>(stream)? != [SECURITY_NONE] {
		return Err(invalid("unsupported security type"));
	}
	stream.write_all(&0u32.to_be_bytes())?;
	let _shared = read::<1>(stream)?;

	let name = b"remowt";
	let mut init = Vec::new();
	init.extend(size.0.to_be_bytes());
	init.extend(size.1.to_be_bytes());
	init.extend(PixelFormat::default().to_wire());
	init.extend((name.len() as u32).to_be_bytes());
	init.extend(name);
	stream.write_all(&init)?;
	stream.set_read_timeout(None)
}

fn serve(
	mut stream: UnixStream,
	id: ViewerId,
	size: (u16, u16),
	events: &Events,
) -> io::Result<()> {
	handshake(&mut stream, size)?;
	let settings = Arc::new(Mutex::new(Settings {
		format: PixelFormat::default(),
		zrle: false,
		cursor: false,
	}));
	let (to_viewer, updates) = channel();
	let writer = {
		let stream = stream.try_clone()?;
		let settings = settings.clone();
		std::thread::spawn(move || {
			if let Err(e) = write_updates(&stream, &updates, &settings, size) {
				debug!(?id, "sending to the viewer failed: {e}");
			}
			let _ = stream.shutdown(std::net::Shutdown::Both);
		})
	};
	let send = |event| {
		events
			.send((id, event))
			.map_err(|_| io::Error::other("the compositor is gone"))
	};
	send(FromViewer::Joined(to_viewer.clone()))?;

	let mut held = Held::default();
	let mut reader = Reader {
		from: BufReader::new(&stream),
		settings: &settings,
		to_viewer,
		held: &mut held,
	};
	let result = loop {
		match reader.next() {
			Ok(Some(event)) => send(event)?,
			Ok(None) => {}
			Err(e) => break Err(e),
		}
	};
	drop(reader);
	send(FromViewer::Left {
		held_keys: held.keys.into_iter().collect(),
		buttons: held.buttons,
	})?;
	let _ = stream.shutdown(std::net::Shutdown::Both);
	let _ = writer.join();
	result
}

#[derive(Default)]
struct Held {
	keys: BTreeSet<u32>,
	buttons: u8,
}

struct Reader<'a, R> {
	from: R,
	settings: &'a Mutex<Settings>,
	to_viewer: Sender<ToViewer>,
	held: &'a mut Held,
}

impl<R: Read> Reader<'_, R> {
	fn next(&mut self) -> io::Result<Option<FromViewer>> {
		let [kind] = read(&mut self.from)?;
		match kind {
			0 => {
				let message = read::<19>(&mut self.from)?;
				let format = PixelFormat::from_wire(&message[3..])
					.ok_or_else(|| invalid("only 32 bit true colour is supported"))?;
				self.settings.lock().expect("not poisoned").format = format;
			}
			2 => {
				let [_, high, low] = read(&mut self.from)?;
				let mut encodings = Vec::new();
				for _ in 0..u16::from_be_bytes([high, low]) {
					encodings.push(i32::from_be_bytes(read(&mut self.from)?));
				}
				let mut settings = self.settings.lock().expect("not poisoned");
				settings.zrle = encodings.contains(&ZRLE);
				settings.cursor = encodings.contains(&CURSOR);
				drop(settings);
				if encodings.contains(&QEMU_KEYS) {
					let _ = self.to_viewer.send(ToViewer::AcceptScanCodes);
				}
				if encodings.contains(&QEMU_POINTER) {
					return Ok(Some(FromViewer::KnowsRelative));
				}
			}
			3 => {
				let [incremental, ..] = read::<9>(&mut self.from)?;
				return Ok(Some(FromViewer::WantsFrame {
					whole: incremental == 0,
				}));
			}
			4 => {
				let _ = read::<7>(&mut self.from)?;
				debug!("ignoring a key without a scan code");
			}
			5 => {
				let [buttons, x0, x1, y0, y1] = read(&mut self.from)?;
				let before = std::mem::replace(&mut self.held.buttons, buttons);
				return Ok(Some(FromViewer::Pointer {
					x: u16::from_be_bytes([x0, x1]),
					y: u16::from_be_bytes([y0, y1]),
					before,
					buttons,
				}));
			}
			6 => {
				let [_, _, _, len @ ..] = read::<7>(&mut self.from)?;
				let len = u64::from(i32::from_be_bytes(len).unsigned_abs());
				if len > MAX_CUT_TEXT {
					return Err(invalid("the clipboard is too large"));
				}
				skip(&mut self.from, len)?;
			}
			255 => {
				let [kind] = read(&mut self.from)?;
				if kind != 0 {
					return Err(invalid(format!("unknown QEMU message {kind}")));
				}
				let message = read::<10>(&mut self.from)?;
				let down = message[..2] != [0, 0];
				let [.., a, b, c, d] = message;
				let Some(key) = keys::from_scan_code(u32::from_be_bytes([a, b, c, d])) else {
					return Ok(None);
				};
				let changed = if down {
					self.held.keys.insert(key)
				} else {
					self.held.keys.remove(&key)
				};
				return Ok(changed.then_some(FromViewer::Key { key, down }));
			}
			kind => return Err(invalid(format!("unknown message {kind}"))),
		}
		Ok(None)
	}
}

fn write_updates(
	mut stream: &UnixStream,
	updates: &Receiver<ToViewer>,
	settings: &Mutex<Settings>,
	size: (u16, u16),
) -> io::Result<()> {
	let mut encoder = Encoder::new();
	for message in updates {
		let settings = *settings.lock().expect("not poisoned");
		let mut rects: u16 = 0;
		let mut body = Vec::new();
		match message {
			ToViewer::AcceptScanCodes => {
				rects += 1;
				rect_header(&mut body, [0; 4], QEMU_KEYS);
			}
			ToViewer::Relative(relative) => {
				rects += 1;
				let place = [u16::from(!relative), 0, size.0, size.1];
				rect_header(&mut body, place, QEMU_POINTER);
			}
			ToViewer::Update(update) => {
				if let Some(cursor) = update.cursor.filter(|_| settings.cursor) {
					rects += 1;
					let (x, y) = cursor.hotspot;
					rect_header(&mut body, [x, y, cursor.width, cursor.height], CURSOR);
					encode::cursor(&mut body, &cursor, settings.format);
				}
				for (rect, pixels) in update.rects {
					rects += 1;
					let place = [rect.x, rect.y, rect.width, rect.height];
					if settings.zrle {
						rect_header(&mut body, place, ZRLE);
						encoder.zrle(&mut body, rect.width, &pixels, settings.format)?;
					} else {
						rect_header(&mut body, place, 0);
						encode::raw(&mut body, &pixels, settings.format);
					}
				}
			}
		}
		let [high, low] = rects.to_be_bytes();
		stream.write_all(&[0, 0, high, low])?;
		stream.write_all(&body)?;
	}
	Ok(())
}

fn rect_header(out: &mut Vec<u8>, place: [u16; 4], encoding: i32) {
	for value in place {
		out.extend(value.to_be_bytes());
	}
	out.extend(encoding.to_be_bytes());
}
