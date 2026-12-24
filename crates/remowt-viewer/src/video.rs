use std::collections::HashMap;
use std::io;
use std::process;
use std::sync::mpsc::Sender;

use remowt_link_shared::window::{Command, MAX_VIDEOS, Rect, Video};
use remowt_video::CODEC;
use tracing::warn;

use crate::decoder::{self, Picture, Process};

/// The videos in the windows of a host, which may send anything.
pub(crate) struct Videos {
	command: process::Command,
	process: Option<Process>,
	videos: HashMap<u32, (decoder::Video, Rect)>,
	commands: Sender<Command>,
	failed: bool,
}

fn invalid(message: &str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Videos {
	/// The command starts a process that calls [`decoder::serve`].
	pub(crate) fn new(command: process::Command, commands: Sender<Command>) -> Self {
		Self {
			command,
			process: None,
			videos: HashMap::new(),
			commands,
			failed: false,
		}
	}

	pub(crate) fn close(&mut self, window: u32) {
		let (Some((video, _)), Some(process)) = (self.videos.remove(&window), &mut self.process)
		else {
			return;
		};
		if let Err(e) = process.close(&video) {
			self.fail(&e);
		}
	}

	/// After an error the host is asked to send no more videos, and those it still sends are
	/// ignored. It sends what they showed in another way then.
	fn fail(&mut self, error: &io::Error) {
		warn!("a video of the host can't be shown: {error}");
		self.failed = true;
		self.videos.clear();
		self.process = None;
		let _ = self.commands.send(Command::Codecs(Vec::new()));
	}

	pub(crate) fn decode(&mut self, window: u32, video: Video) -> Option<(Rect, Picture)> {
		if self.failed {
			return None;
		}
		match self.try_decode(window, &video) {
			Ok(picture) => Some((video.rect, picture)),
			Err(e) => {
				self.fail(&e);
				None
			}
		}
	}

	fn try_decode(&mut self, window: u32, video: &Video) -> io::Result<Picture> {
		if video.codec != CODEC {
			return Err(invalid("another codec"));
		}
		let process = match &mut self.process {
			Some(process) => process,
			none => none.insert(Process::start(&mut self.command)?),
		};
		if video.start {
			if !self.videos.contains_key(&window) && self.videos.len() >= MAX_VIDEOS {
				return Err(invalid("too many videos"));
			}
			let opened = process.open(window, video.rect.width, video.rect.height)?;
			self.videos.insert(window, (opened, video.rect.clone()));
		}
		let (opened, rect) = self
			.videos
			.get(&window)
			.ok_or_else(|| invalid("a video without a start"))?;
		if *rect != video.rect {
			return Err(invalid("a video that moved"));
		}
		process.decode(opened, &video.data)
	}
}
