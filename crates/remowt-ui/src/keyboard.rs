use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt as _;
use std::time::{Duration, Instant};

use kbvm::lookup::LookupTable;
use kbvm::xkb::Context;
use kbvm::xkb::diagnostic::Diagnostic;
use kbvm::{Components, GroupIndex, Keycode, Keysym, ModifierMask, syms};
use tracing::error;

use crate::Input;

const MAX_KEYMAP: u32 = 4 << 20;

#[derive(Debug, PartialEq)]
pub enum Pressed {
	Input(Input),
	Paste,
}

struct Repeat {
	key: u32,
	at: Instant,
}

pub struct Keyboard {
	table: Option<LookupTable>,
	components: Components,
	delay: Duration,
	interval: Option<Duration>,
	repeat: Option<Repeat>,
}

impl Default for Keyboard {
	fn default() -> Self {
		Self::new()
	}
}

impl Keyboard {
	pub fn new() -> Self {
		Self {
			table: None,
			components: Components::default(),
			delay: Duration::from_millis(500),
			interval: Some(Duration::from_millis(40)),
			repeat: None,
		}
	}

	pub fn keymap(&mut self, fd: OwnedFd, size: u32) {
		match read_keymap(fd, size) {
			Ok(keymap) => self.load(&keymap),
			Err(e) => error!("reading the keymap failed: {e}"),
		}
	}

	pub fn load(&mut self, keymap: &[u8]) {
		let mut diagnostics: Vec<Diagnostic> = Vec::new();
		match Context::default().keymap_from_bytes(&mut diagnostics, None, keymap) {
			Ok(keymap) => self.table = Some(keymap.to_builder().build_lookup_table()),
			Err(e) => error!("the compositor sent an invalid keymap: {e}"),
		}
	}

	pub fn modifiers(&mut self, pressed: u32, latched: u32, locked: u32, group: u32) {
		self.components.mods_pressed = ModifierMask(pressed);
		self.components.mods_latched = ModifierMask(latched);
		self.components.mods_locked = ModifierMask(locked);
		self.components.group_locked = GroupIndex(group);
		self.components.update_effective();
	}

	pub fn repeat_info(&mut self, rate: i32, delay: i32) {
		self.interval = u32::try_from(rate)
			.ok()
			.filter(|rate| *rate > 0)
			.map(|rate| Duration::from_secs(1) / rate);
		self.delay = Duration::from_millis(u64::try_from(delay).unwrap_or_default());
	}

	pub fn press(&mut self, key: u32) -> Vec<Pressed> {
		let repeats = self
			.table
			.as_ref()
			.is_some_and(|table| table.repeats(Keycode::from_evdev(key)));
		if repeats && self.interval.is_some() {
			self.repeat = Some(Repeat {
				key,
				at: Instant::now() + self.delay,
			});
		}
		self.look_up(key)
	}

	pub fn release(&mut self, key: u32) {
		self.repeat.take_if(|repeat| repeat.key == key);
	}

	pub fn leave(&mut self) {
		self.repeat = None;
	}

	pub fn next_repeat(&self) -> Option<Instant> {
		self.repeat.as_ref().map(|repeat| repeat.at)
	}

	pub fn repeated(&mut self) -> Vec<Pressed> {
		let now = Instant::now();
		let (Some(repeat), Some(interval)) = (&mut self.repeat, self.interval) else {
			return Vec::new();
		};
		if repeat.at > now {
			return Vec::new();
		}
		repeat.at = now + interval;
		let key = repeat.key;
		self.look_up(key)
	}

	/// The character of a key pressed together with Control, whatever the layout, and whether Shift
	/// is held too.
	pub fn control(&self, key: u32) -> Option<(char, bool)> {
		let mods = self.components.mods;
		if !mods.contains(ModifierMask::CONTROL) {
			return None;
		}
		let character = self
			.table
			.as_ref()?
			.lookup(self.components.group, mods, Keycode::from_evdev(key))
			.with_ctrl_transform(false)
			.into_iter()
			.find_map(|props| props.char())?;
		Some((
			character.to_ascii_lowercase(),
			mods.contains(ModifierMask::SHIFT),
		))
	}

	fn look_up(&self, key: u32) -> Vec<Pressed> {
		let Some(table) = &self.table else {
			return Vec::new();
		};
		let mods = self.components.mods;
		let control = mods.contains(ModifierMask::CONTROL);
		let shift = mods.contains(ModifierMask::SHIFT);
		let other = mods.contains(ModifierMask::ALT) || mods.contains(ModifierMask::SUPER);
		table
			.lookup(self.components.group, mods, Keycode::from_evdev(key))
			.with_ctrl_transform(false)
			.into_iter()
			.filter_map(|props| pressed(props.keysym(), props.char(), control, shift, other))
			.collect()
	}
}

fn pressed(
	keysym: Keysym,
	char: Option<char>,
	control: bool,
	shift: bool,
	other: bool,
) -> Option<Pressed> {
	let input = match keysym {
		syms::Return | syms::KP_Enter => Input::Enter,
		syms::Escape => Input::Escape,
		syms::Up | syms::KP_Up => Input::Up,
		syms::Down | syms::KP_Down => Input::Down,
		syms::Page_Up | syms::KP_Page_Up => Input::PageUp,
		syms::Page_Down | syms::KP_Page_Down => Input::PageDown,
		syms::ISO_Left_Tab => Input::Previous,
		syms::Tab if shift => Input::Previous,
		syms::Tab => Input::Next,
		syms::BackSpace => Input::Backspace,
		syms::Insert if shift => return Some(Pressed::Paste),
		_ if control => match char?.to_ascii_lowercase() {
			'v' => return Some(Pressed::Paste),
			'u' => Input::Clear,
			_ => return None,
		},
		_ if other => return None,
		_ => Input::Text(char.filter(|c| !c.is_control())?.to_string()),
	};
	Some(Pressed::Input(input))
}

fn read_keymap(fd: OwnedFd, size: u32) -> io::Result<Vec<u8>> {
	if size > MAX_KEYMAP {
		return Err(io::Error::other("the keymap is too large"));
	}
	let mut keymap = vec![0; size as usize];
	File::from(fd).read_exact_at(&mut keymap, 0)?;
	while keymap.last() == Some(&0) {
		keymap.pop();
	}
	Ok(keymap)
}
