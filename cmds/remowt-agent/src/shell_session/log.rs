use std::collections::VecDeque;

use super::wire::{End, Size, Welcome};

pub const LIMIT: usize = 4 << 20;
const AHEAD: u64 = 1 << 20;
const CHUNK: usize = 64 << 10;

pub enum Next {
	Output(Vec<u8>),
	Ended(End),
	Nothing,
	Replaced,
}

pub struct Log {
	kept: VecDeque<u8>,
	end: u64,
	sent: u64,
	seen: u64,
	sizes: Vec<Size>,
	screen: Option<(Size, Vec<u8>)>,
	client: Option<u64>,
	clients: u64,
	pub ended: Option<End>,
}

impl Log {
	pub fn new(cols: u16, rows: u16) -> Self {
		Self {
			kept: VecDeque::new(),
			end: 0,
			sent: 0,
			seen: 0,
			sizes: vec![Size { at: 0, cols, rows }],
			screen: None,
			client: None,
			clients: 0,
			ended: None,
		}
	}

	fn start(&self) -> u64 {
		self.end - self.kept.len() as u64
	}

	fn drop_before(&mut self, at: u64) {
		let gone = at.saturating_sub(self.start()).min(self.kept.len() as u64);
		self.kept.drain(..gone as usize);
		if self.kept.len() < CHUNK {
			self.kept.shrink_to(CHUNK);
		}
		let start = self.start();
		let current = self.sizes.iter().rposition(|size| size.at <= start);
		self.sizes.drain(..current.unwrap_or(0));
	}

	pub fn is_full(&self) -> bool {
		self.client.is_some() && self.end - self.sent >= AHEAD
	}

	pub fn push(&mut self, output: &[u8]) {
		self.kept.extend(output);
		self.end += output.len() as u64;
		self.drop_before(self.end.saturating_sub(LIMIT as u64));
	}

	pub fn resized(&mut self, cols: u16, rows: u16) {
		let at = self.end;
		if self.sizes.last().is_some_and(|last| last.at == at) {
			self.sizes.pop();
		}
		self.sizes.push(Size { at, cols, rows });
	}

	pub fn keep(&mut self, size: Size, data: Vec<u8>) {
		let newest = self.screen.as_ref().map_or(0, |(kept, _)| kept.at);
		if size.at < newest || size.at > self.sent {
			return;
		}
		self.screen = Some((size, data));
		self.drop_before(size.at);
	}

	pub fn attach(&mut self) -> (u64, Welcome, Option<Vec<u8>>) {
		self.clients += 1;
		self.client = Some(self.clients);
		let start = self.start();
		let welcome = Welcome {
			start,
			seen: self.seen.max(start),
			sizes: self.sizes.clone(),
			screen: self.screen.as_ref().map(|(size, _)| *size),
		};
		self.sent = start;
		let screen = self.screen.as_ref().map(|(_, data)| data.clone());
		(self.clients, welcome, screen)
	}

	pub fn detach(&mut self, client: u64) {
		if self.client == Some(client) {
			self.client = None;
		}
	}

	pub fn next(&mut self, client: u64) -> Next {
		if self.client != Some(client) {
			return Next::Replaced;
		}
		let from = (self.sent - self.start()) as usize;
		if from < self.kept.len() {
			let to = self.kept.len().min(from + CHUNK);
			self.sent += (to - from) as u64;
			self.seen = self.seen.max(self.sent);
			return Next::Output(self.kept.range(from..to).copied().collect());
		}
		match self.ended {
			Some(end) => Next::Ended(end),
			None => Next::Nothing,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{AHEAD, LIMIT, Log, Next};
	use crate::shell_session::wire::Size;

	fn taken(log: &mut Log, client: u64) -> Vec<u8> {
		let mut all = Vec::new();
		while let Next::Output(part) = log.next(client) {
			all.extend(part);
		}
		all
	}

	fn size(at: u64, cols: u16) -> Size {
		Size { at, cols, rows: 24 }
	}

	#[test]
	fn a_client_gets_what_was_printed_before_and_after_it_came() {
		let mut log = Log::new(80, 24);
		log.push(b"before ");
		let (client, welcome, screen) = log.attach();
		assert_eq!((welcome.start, welcome.seen), (0, 0));
		assert!(screen.is_none());
		log.push(b"after");
		assert_eq!(taken(&mut log, client), b"before after");

		let (_, again, _) = log.attach();
		assert_eq!((again.start, again.seen), (0, 12));
		assert!(matches!(log.next(client), Next::Replaced));
		let (_, again, _) = log.attach();
		assert_eq!((again.start, again.seen), (0, 12));
	}

	#[test]
	fn a_kept_screen_stands_for_the_output_before_it() {
		let mut log = Log::new(80, 24);
		log.push(b"0123");
		log.resized(100, 24);
		log.push(b"4567");
		log.resized(120, 24);
		let (client, ..) = log.attach();
		log.keep(size(4, 100), b"too early".to_vec());
		assert_eq!(taken(&mut log, client), b"01234567");
		log.keep(size(6, 100), b"screen".to_vec());
		log.keep(size(5, 100), b"older".to_vec());
		log.push(b"89");

		let (client, welcome, screen) = log.attach();
		assert_eq!((welcome.start, welcome.seen), (6, 8));
		assert_eq!(welcome.screen, Some(size(6, 100)));
		assert_eq!(welcome.sizes, [size(4, 100), size(8, 120)]);
		assert_eq!(screen.as_deref(), Some(b"screen".as_slice()));
		assert_eq!(taken(&mut log, client), b"6789");
	}

	#[test]
	fn without_a_client_the_oldest_output_goes() {
		let mut log = Log::new(80, 24);
		for i in 0..(LIMIT / 1024 + 3) {
			assert!(!log.is_full());
			log.push(&[i as u8; 1024]);
		}
		let (client, welcome, _) = log.attach();
		assert_eq!((welcome.start, welcome.seen), (3 * 1024, 3 * 1024));
		let all = taken(&mut log, client);
		assert_eq!((all.len(), all[0]), (LIMIT, 3));
	}

	#[test]
	fn a_client_that_falls_behind_holds_the_program_up() {
		let mut log = Log::new(80, 24);
		let (client, ..) = log.attach();
		log.push(&vec![0; AHEAD as usize]);
		assert!(log.is_full());
		taken(&mut log, client);
		assert!(!log.is_full());
		log.push(&vec![0; AHEAD as usize]);
		log.detach(client);
		assert!(!log.is_full());
	}
}
