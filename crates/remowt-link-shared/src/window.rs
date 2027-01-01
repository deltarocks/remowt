use std::io::{self, Read, Write};

pub use crate::generated::remowt::window::*;
use crate::pds::{Input, Output};

/// What this side speaks. A message never changes, but gets a successor with another tag, which is
/// only sent to a peer that knows the version it came with.
pub const VERSIONS: Versions = Versions {
	oldest: 4,
	newest: 6,
};
pub const SHARED_SINCE: u16 = 5;
pub const ICONS_SINCE: u16 = 6;
/// How many videos a viewer has to decode at once.
pub const MAX_VIDEOS: usize = 8;
pub const SCALE_UNIT: f64 = 120.0;
pub const FIXED_UNIT: f64 = 256.0;

const MAX_MESSAGE: u32 = 512 << 20;

pub trait Message: Sized {
	fn encode(&self) -> io::Result<Vec<u8>>;
	fn decode(message: Vec<u8>) -> io::Result<Self>;
}

fn invalid(e: impl ToString) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

impl Versions {
	/// The newest version that both sides speak.
	pub fn common(&self, theirs: &Self) -> io::Result<u16> {
		let newest = self.newest.min(theirs.newest);
		if newest < self.oldest.max(theirs.oldest) {
			return Err(invalid(format!(
				"the peer speaks the versions {} to {}, and this side {} to {}",
				theirs.oldest, theirs.newest, self.oldest, self.newest
			)));
		}
		Ok(newest)
	}
}

macro_rules! message {
	($ty:ident, $codec:ident) => {
		impl Message for $ty {
			fn encode(&self) -> io::Result<Vec<u8>> {
				let mut output = Output::new();
				$codec::serialize(self, &mut output).map_err(invalid)?;
				Ok(output.into_inner())
			}

			fn decode(message: Vec<u8>) -> io::Result<Self> {
				let mut input = Input::over(bytes::Bytes::from(message));
				let decoded = $codec::deserialize(&mut input).map_err(invalid)?;
				if input.remaining() != 0 {
					return Err(invalid("trailing bytes"));
				}
				Ok(decoded)
			}
		}
	};
}

message!(Event, event);
message!(Command, command);

pub fn send(to: &mut impl Write, message: &impl Message) -> io::Result<()> {
	let message = message.encode()?;
	let len = u32::try_from(message.len()).map_err(invalid)?;
	to.write_all(&len.to_be_bytes())?;
	to.write_all(&message)?;
	to.flush()
}

pub fn receive<M: Message>(from: &mut impl Read) -> io::Result<M> {
	let mut len = [0; 4];
	from.read_exact(&mut len)?;
	let len = u32::from_be_bytes(len);
	if len > MAX_MESSAGE {
		return Err(invalid("the message is too large"));
	}
	let mut message = Vec::new();
	let read = from.take(u64::from(len)).read_to_end(&mut message)?;
	if read != len as usize {
		return Err(io::ErrorKind::UnexpectedEof.into());
	}
	M::decode(message)
}

#[cfg(test)]
mod tests {
	use super::{
		Command, Event, Frame, Patch, PointerAt, Rect, Size, Versions, Video, receive, send,
	};

	#[test]
	fn the_newest_common_version_is_used() {
		let from = |oldest, newest| Versions { oldest, newest };
		let ours = from(4, 6);
		for (theirs, common) in [((4, 6), 6), ((5, 9), 6), ((1, 4), 4), ((5, 5), 5)] {
			let theirs = from(theirs.0, theirs.1);
			assert_eq!(ours.common(&theirs).expect("common"), common);
			assert_eq!(theirs.common(&ours).expect("common"), common);
		}
		assert!(ours.common(&from(1, 3)).is_err());
		assert!(ours.common(&from(7, 9)).is_err());
		assert!(ours.common(&from(6, 4)).is_err());
	}

	#[test]
	fn messages_survive_the_stream() {
		let frame = Event::Frame(Frame {
			id: 7,
			size: Size {
				width: 10,
				height: 20,
			},
			pixels: Size {
				width: 15,
				height: 30,
			},
			video: Some(Video {
				rect: Rect {
					x: 0,
					y: 0,
					width: 2,
					height: 4,
				},
				codec: "vp9".to_owned(),
				start: true,
				data: vec![9; 3],
			}),
			patches: vec![Patch {
				rect: Rect {
					x: -1,
					y: 2,
					width: 3,
					height: 4,
				},
				data: vec![1, 2, 3].into(),
			}],
		});
		let pointer = Command::Pointer(PointerAt {
			id: 1,
			x: -256,
			y: 128,
		});
		let mut stream = Vec::new();
		send(&mut stream, &frame).expect("sent");
		send(&mut stream, &pointer).expect("sent");
		let mut stream = stream.as_slice();
		assert_eq!(receive::<Event>(&mut stream).expect("received"), frame);
		assert_eq!(receive::<Command>(&mut stream).expect("received"), pointer);
		assert!(receive::<Command>(&mut stream).is_err());
	}
}
