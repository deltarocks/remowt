use std::io::{self, BufReader, BufWriter, Read as _};
use std::os::unix::net::UnixStream;
use std::process;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use anyhow::{Context as _, bail};
use flate2::read::ZlibDecoder;
use remowt_link_shared::window::{Command, Event, Frame, Rect, Size, VERSIONS, receive, send};
use remowt_ui_prompt::Prompter;
use remowt_video::CODEC;
use tracing::debug;

use crate::consent::{Choice, Use};
use crate::decoder::Picture;
use crate::video::Videos;

mod ask;
mod consent;
pub mod decoder;
mod video;
mod wayland;

const MAX_SIDE: u32 = 16384;

struct Drawing {
	id: u32,
	size: Size,
	pixels: Size,
	patches: Vec<(Rect, Content)>,
}

enum Content {
	Exact(Vec<u32>),
	Video(Picture),
}

impl Content {
	/// Copies a row, of as many pixels as `to` has.
	fn copy_row(&self, row: usize, to: &mut [u32]) {
		match self {
			Self::Exact(pixels) => to.copy_from_slice(&pixels[row * to.len()..][..to.len()]),
			Self::Video(picture) => picture.copy_row(row, to),
		}
	}
}

enum Incoming {
	Event(Event),
	Draw(Drawing),
	Answer(Use, Choice),
	Ended,
}

#[derive(Clone)]
struct Events {
	to: Sender<Incoming>,
	wake: Arc<UnixStream>,
}

impl Events {
	/// Whether the windows are still there.
	fn send(&self, event: Incoming) -> bool {
		self.to.send(event).is_ok() && ask::wake(&self.wake)
	}
}

/// Shows the windows of a compositor until it ends the connection. The prompter asks the user about
/// the clipboard, and has to say itself which host it is about. The decoder is started when the host
/// sends the first video, and is usually [`decoder::command`].
pub fn show(
	stream: UnixStream,
	host: &str,
	prompter: impl Prompter + 'static,
	decoder: process::Command,
) -> anyhow::Result<()> {
	let mut reader = BufReader::new(stream.try_clone()?);
	send(&mut &stream, &Command::Hello(VERSIONS))?;
	send(&mut &stream, &Command::Codecs(vec![CODEC.to_owned()]))?;
	match receive(&mut reader).context("greeting the compositor")? {
		Event::Hello(theirs) => {
			let version = VERSIONS.common(&theirs)?;
			debug!(version, "greeted the compositor");
		}
		other => bail!("the compositor didn't say hello: {other:?}"),
	}

	let (commands, outgoing) = channel();
	let writer = stream.try_clone()?;
	std::thread::spawn(move || {
		if let Err(e) = write_commands(&writer, &outgoing) {
			debug!("sending to the compositor failed: {e}");
		}
		let _ = writer.shutdown(std::net::Shutdown::Both);
	});
	let (events, incoming) = channel();
	let (wake, woken) = UnixStream::pair()?;
	wake.set_nonblocking(true)?;
	woken.set_nonblocking(true)?;
	let events = Events {
		to: events,
		wake: Arc::new(wake),
	};
	let questions = ask::start(prompter, events.clone())?;
	let mut videos = Videos::new(decoder, commands.clone());
	std::thread::spawn(move || {
		if let Err(e) = read_events(&mut reader, &events, &mut videos) {
			debug!("the compositor is gone: {e}");
		}
		events.send(Incoming::Ended);
	});

	let result = wayland::run(host, &incoming, &woken, commands, questions);
	let _ = stream.shutdown(std::net::Shutdown::Both);
	result
}

fn write_commands(stream: &UnixStream, outgoing: &Receiver<Command>) -> io::Result<()> {
	let mut stream = BufWriter::new(stream);
	for command in outgoing {
		send(&mut stream, &command)?;
	}
	Ok(())
}

fn read_events(
	stream: &mut BufReader<UnixStream>,
	events: &Events,
	videos: &mut Videos,
) -> io::Result<()> {
	loop {
		let event = match receive(stream)? {
			Event::Frame(frame) => Incoming::Draw(unpack(frame, videos)?),
			event => {
				if let Event::Closed(id) = &event {
					videos.close(*id);
				}
				Incoming::Event(event)
			}
		};
		if !events.send(event) {
			return Ok(());
		}
	}
}

fn invalid(message: &str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check(rect: &Rect, window: &Size) -> io::Result<()> {
	let fits = |at: i32, len: u32, limit: u32| {
		u32::try_from(at)
			.ok()
			.and_then(|at| at.checked_add(len))
			.is_some_and(|end| end <= limit)
	};
	if fits(rect.x, rect.width, window.width) && fits(rect.y, rect.height, window.height) {
		Ok(())
	} else {
		Err(invalid("a change lies outside its window"))
	}
}

fn unpack(frame: Frame, videos: &mut Videos) -> io::Result<Drawing> {
	let Frame {
		id,
		size,
		pixels,
		video,
		patches,
	} = frame;
	for side in [size.width, size.height, pixels.width, pixels.height] {
		if !(1..=MAX_SIDE).contains(&side) {
			return Err(invalid("a window has an impossible size"));
		}
	}
	let mut unpacked = Vec::new();
	if let Some(video) = video {
		check(&video.rect, &pixels)?;
		let decoded = videos.decode(id, video);
		unpacked.extend(decoded.map(|(rect, picture)| (rect, Content::Video(picture))));
	}
	for patch in patches {
		check(&patch.rect, &pixels)?;
		let Rect { width, height, .. } = patch.rect;
		let mut bytes = vec![0; width as usize * height as usize * 4];
		let mut zlib = ZlibDecoder::new(&patch.data[..]);
		zlib.read_exact(&mut bytes)?;
		let content = bytes
			.as_chunks::<4>()
			.0
			.iter()
			.map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
			.collect();
		unpacked.push((patch.rect, Content::Exact(content)));
	}
	Ok(Drawing {
		id,
		size,
		pixels,
		patches: unpacked,
	})
}

#[cfg(test)]
mod tests {
	use std::io::Write as _;

	use flate2::Compression;
	use flate2::write::ZlibEncoder;
	use remowt_link_shared::window::{Frame, Patch, Rect, Size};

	use super::{Drawing, Videos};

	fn unpack(frame: Frame) -> std::io::Result<Drawing> {
		let (commands, _) = std::sync::mpsc::channel();
		super::unpack(frame, &mut Videos::new(crate::decoder::command(), commands))
	}

	fn frame(x: i32, width: u32, bytes: usize) -> Frame {
		let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
		zlib.write_all(&vec![1; bytes]).expect("compressed");
		let size = Size {
			width: 4,
			height: 1,
		};
		Frame {
			id: 1,
			size: size.clone(),
			pixels: size,
			video: None,
			patches: vec![Patch {
				rect: Rect {
					x,
					y: 0,
					width,
					height: 1,
				},
				data: zlib.finish().expect("compressed"),
			}],
		}
	}

	#[test]
	fn changes_must_fit_their_window() {
		let drawing = unpack(frame(2, 2, 8)).expect("fits");
		let mut row = [0; 2];
		drawing.patches[0].1.copy_row(0, &mut row);
		assert_eq!(row, [0x0101_0101; 2]);
		assert!(unpack(frame(3, 2, 8)).is_err());
		assert!(unpack(frame(-1, 2, 8)).is_err());
		assert!(unpack(frame(1, u32::MAX, 8)).is_err());
		assert!(unpack(frame(0, 2, 4)).is_err());
	}
}
