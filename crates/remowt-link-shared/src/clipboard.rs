use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::sync::mpsc::{Sender, channel};

use tracing::debug;

const CHUNK: usize = 64 << 10;
const MAX_CONTENT: usize = 64 << 20;
const MAX_TRANSFERS: usize = 16;
const MAX_TYPES: usize = 64;
const MAX_TYPE: usize = 256;

struct Transfer {
	to: Sender<Vec<u8>>,
	received: usize,
}

/// Contents of the other side's clipboard on their way to local applications.
#[derive(Default)]
pub struct Transfers {
	next: u32,
	running: HashMap<u32, Transfer>,
}

impl Transfers {
	pub fn start(&mut self, application: OwnedFd) -> Option<u32> {
		if self.running.len() >= MAX_TRANSFERS {
			debug!("too many clipboard transfers");
			return None;
		}
		let id = self.next;
		self.next = self.next.wrapping_add(1);
		let (to, chunks) = channel::<Vec<u8>>();
		std::thread::spawn(move || {
			let mut application = File::from(application);
			for chunk in chunks {
				if application.write_all(&chunk).is_err() {
					return;
				}
			}
		});
		self.running.insert(id, Transfer { to, received: 0 });
		Some(id)
	}

	/// An empty chunk ends the transfer.
	pub fn received(&mut self, id: u32, chunk: Vec<u8>) {
		let Some(transfer) = self.running.get_mut(&id) else {
			return;
		};
		transfer.received += chunk.len();
		let more = !chunk.is_empty() && transfer.received <= MAX_CONTENT;
		if !more || transfer.to.send(chunk).is_err() {
			self.running.remove(&id);
		}
	}

	pub fn cancel(&mut self) {
		self.running.clear();
	}
}

/// Reads what an application writes and passes it on in chunks, the last one empty.
pub fn send_content(application: OwnedFd, mut send: impl FnMut(Vec<u8>) -> bool + Send + 'static) {
	std::thread::spawn(move || {
		let mut application = File::from(application);
		let mut left = MAX_CONTENT;
		let mut buffer = vec![0; CHUNK];
		while left > 0 {
			match application.read(&mut buffer) {
				Ok(0) => break,
				Ok(read) => {
					left = left.saturating_sub(read);
					if !send(buffer[..read].to_vec()) {
						return;
					}
				}
				Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
				Err(e) => {
					debug!("reading an application's clipboard failed: {e}");
					break;
				}
			}
		}
		send(Vec::new());
	});
}

pub fn sane_types(types: Vec<String>) -> Vec<String> {
	types
		.into_iter()
		.filter(|t| !t.is_empty() && t.len() <= MAX_TYPE && !t.contains('\0'))
		.take(MAX_TYPES)
		.collect()
}

#[cfg(test)]
mod tests {
	use std::io::Read as _;
	use std::os::unix::net::UnixStream;

	use super::{Transfers, send_content};

	#[test]
	fn content_arrives_whole_and_ends() {
		let content: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
		let (mut source, source_end) = UnixStream::pair().expect("pair");
		let (sink_end, mut sink) = UnixStream::pair().expect("pair");
		let mut transfers = Transfers::default();
		let id = transfers.start(sink_end.into()).expect("started");
		send_content(source_end.into(), move |chunk| {
			transfers.received(id, chunk);
			true
		});
		let expected = content.clone();
		let writing = std::thread::spawn(move || {
			std::io::Write::write_all(&mut source, &content).expect("written");
		});
		let mut got = Vec::new();
		sink.read_to_end(&mut got).expect("read");
		writing.join().expect("writer");
		assert!(got == expected);
	}

	#[test]
	fn an_empty_answer_closes_the_application_side() {
		let (sink_end, mut sink) = UnixStream::pair().expect("pair");
		let mut transfers = Transfers::default();
		let id = transfers.start(sink_end.into()).expect("started");
		transfers.received(id, Vec::new());
		let mut got = Vec::new();
		sink.read_to_end(&mut got).expect("read");
		assert!(got.is_empty());
		transfers.received(id, vec![1]);
	}
}
