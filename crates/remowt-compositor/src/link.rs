use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use remowt_link_shared::window::{
	Command, Event, Frame, Patch, Rect as WireRect, Role, Size, VERSIONS, Video as WireVideo,
	receive, send,
};
use remowt_video::{CODEC, Encoder, Error};
use smithay::reexports::calloop::channel::Sender as EventSender;
use tracing::{debug, warn};

use crate::motion::{Feedback, Video};
use crate::rfb::Rect;
use crate::socket::{Socket, listen as listen_on};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkId(u64);

pub struct Joined {
	pub to: Sender<ToLink>,
	pub version: u16,
	pub role: Role,
	pub shows: Option<Vec<u32>>,
}

pub enum VideoPart {
	/// The window has no video, or not anymore.
	None,
	Unchanged,
	Encode {
		video: Video,
		content: Vec<u32>,
	},
}

pub struct Drawing {
	pub id: u32,
	pub size: Size,
	pub pixels: Size,
	pub video: VideoPart,
	pub patches: Vec<(Rect, Vec<u32>)>,
	pub feedback: Arc<Feedback>,
}

pub enum ToLink {
	Event(Event),
	Draw(Drawing),
}

pub enum FromLink {
	Joined(Joined),
	Command(Command),
	Left,
}

type Events = EventSender<(LinkId, FromLink)>;

pub fn listen(path: &Path, events: Events) -> io::Result<Socket> {
	static NEXT: AtomicU64 = AtomicU64::new(0);
	listen_on(path, move |stream| {
		let id = LinkId(NEXT.fetch_add(1, Ordering::Relaxed));
		let events = events.clone();
		std::thread::spawn(move || {
			if let Err(e) = serve(&stream, id, &events) {
				debug!(?id, "viewer left: {e}");
			}
		});
	})
}

fn serve(stream: &UnixStream, id: LinkId, events: &Events) -> io::Result<()> {
	stream.set_read_timeout(Some(HELLO_TIMEOUT))?;
	let mut reader = BufReader::new(stream);
	send(&mut { stream }, &Event::Hello(VERSIONS))?;
	let (mut role, mut shows) = (Role::Lead, None);
	let greeted = loop {
		match receive(&mut reader)? {
			Command::Role(given) => role = given,
			Command::Shows(windows) => shows = Some(windows),
			Command::Hello(theirs) => break VERSIONS.common(&theirs),
			_ => return Err(io::ErrorKind::InvalidData.into()),
		}
	};
	let version = match greeted {
		Ok(version) => version,
		Err(e) => {
			warn!("a viewer can't be served: {e}");
			return Ok(());
		}
	};
	debug!(?id, version, ?role, "greeted a viewer");
	stream.set_read_timeout(None)?;

	let (to, outgoing) = channel();
	let writer = {
		let stream = stream.try_clone()?;
		std::thread::spawn(move || {
			if let Err(e) = write_events(&stream, &outgoing) {
				debug!(?id, "sending to the viewer failed: {e}");
			}
			let _ = stream.shutdown(std::net::Shutdown::Both);
		})
	};
	let gone = |_| io::Error::other("the compositor is gone");
	let joined = Joined {
		to,
		version,
		role,
		shows,
	};
	events.send((id, FromLink::Joined(joined))).map_err(gone)?;
	let result = loop {
		match receive(&mut reader) {
			Ok(command) => events
				.send((id, FromLink::Command(command)))
				.map_err(gone)?,
			Err(e) => break Err(e),
		}
	};
	events.send((id, FromLink::Left)).map_err(gone)?;
	let _ = stream.shutdown(std::net::Shutdown::Both);
	let _ = writer.join();
	result
}

fn write_events(stream: &UnixStream, outgoing: &Receiver<ToLink>) -> io::Result<()> {
	let mut stream = BufWriter::new(stream);
	let mut videos = HashMap::new();
	for message in outgoing {
		let event = match message {
			ToLink::Event(event) => {
				if let Event::Closed(id) = &event {
					videos.remove(id);
				}
				event
			}
			ToLink::Draw(drawing) => Event::Frame(compress(drawing, &mut videos)?),
		};
		send(&mut stream, &event)?;
	}
	Ok(())
}

fn wire_rect(rect: Rect) -> WireRect {
	WireRect {
		x: rect.x.into(),
		y: rect.y.into(),
		width: rect.width.into(),
		height: rect.height.into(),
	}
}

struct Encoding {
	encoder: Encoder,
	last: Instant,
}

fn encode(
	id: u32,
	video: &Video,
	content: &[u32],
	videos: &mut HashMap<u32, Encoding>,
) -> Result<WireVideo, Error> {
	if video.start {
		let (width, height) = (video.rect.width.into(), video.rect.height.into());
		let encoder = Encoder::new(width, height, video.kbit)?;
		let last = Instant::now();
		videos.insert(id, Encoding { encoder, last });
	}
	let encoding = videos.get_mut(&id).ok_or(Error::Start)?;
	let since_last = encoding.last.elapsed();
	encoding.last = Instant::now();
	let data = encoding.encoder.encode(content, video.kbit, since_last)?;
	Ok(WireVideo {
		rect: wire_rect(video.rect),
		codec: CODEC.to_owned(),
		start: video.start,
		data,
	})
}

fn compress(drawing: Drawing, videos: &mut HashMap<u32, Encoding>) -> io::Result<Frame> {
	let Drawing {
		id,
		size,
		pixels,
		video,
		mut patches,
		feedback,
	} = drawing;
	let video = match video {
		VideoPart::None => {
			videos.remove(&id);
			None
		}
		VideoPart::Unchanged => None,
		VideoPart::Encode { video, content } => match encode(id, &video, &content, videos) {
			Ok(video) => Some(video),
			Err(e) => {
				debug!(id, "a window can't be sent as video: {e}");
				videos.remove(&id);
				feedback.refused.store(true, Ordering::Relaxed);
				patches.push((video.rect, content));
				None
			}
		},
	};
	let patches: Vec<Patch> = patches
		.into_iter()
		.map(|(rect, pixels)| {
			let bytes: Vec<u8> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
			let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
			zlib.write_all(&bytes)?;
			Ok(Patch {
				rect: wire_rect(rect),
				data: zlib.finish()?,
			})
		})
		.collect::<io::Result<_>>()?;
	let packed = patches.iter().map(|patch| patch.data.len()).sum();
	feedback.packed.store(packed, Ordering::Relaxed);
	Ok(Frame {
		id,
		size,
		pixels,
		video,
		patches,
	})
}
