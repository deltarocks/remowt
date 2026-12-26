use std::io;
use std::path::Path;

use smithay::input::keyboard::{XkbConfig, xkb};
use smithay::input::{Seat, keyboard::KeyboardHandle};
use tracing::info;

use crate::state::State;

const US: &str = include_str!("../assets/us.xkb");
const NAME: &str = "remowt";
const ROOT: &str = "XKB_CONFIG_ROOT";
const RULES: &str = "\
! model = keycodes types compat symbols
* = remowt remowt remowt remowt
";

const REPEAT_DELAY: i32 = 400;
const REPEAT_RATE: i32 = 30;

/// Adds a keyboard with the layout of `XKB_DEFAULT_LAYOUT`, or the built-in one where the machine
/// has no layouts installed.
pub fn add_keyboard(seat: &mut Seat<State>) -> anyhow::Result<KeyboardHandle<State>> {
	if let Ok(keyboard) = seat.add_keyboard(XkbConfig::default(), REPEAT_DELAY, REPEAT_RATE) {
		return Ok(keyboard);
	}
	info!("no keyboard layouts are installed, using the built-in one");
	let dir = tempfile::Builder::new().prefix("remowt-xkb.").tempdir()?;
	unpack(dir.path())?;
	let before = std::env::var_os(ROOT);
	// SAFETY: the compositor calls this while it is still single-threaded.
	unsafe { std::env::set_var(ROOT, dir.path()) };
	let config = XkbConfig {
		rules: NAME,
		model: NAME,
		layout: "us",
		variant: "",
		options: Some(String::new()),
	};
	let keyboard = seat.add_keyboard(config, REPEAT_DELAY, REPEAT_RATE);
	// SAFETY: as above.
	unsafe {
		match before {
			Some(root) => std::env::set_var(ROOT, root),
			None => std::env::remove_var(ROOT),
		}
	}
	keyboard.map_err(|e| anyhow::anyhow!("loading the built-in keyboard layout: {e}"))
}

pub fn keymap_text(state: &mut State) -> String {
	let Some(keyboard) = state.seat.get_keyboard() else {
		return String::new();
	};
	keyboard.with_xkb_state(state, |context| {
		let xkb = context.xkb().lock().expect("not poisoned");
		let keymap = unsafe { xkb.keymap() };
		keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
	})
}

fn unpack(dir: &Path) -> io::Result<()> {
	let write = |kind: &str, content: &str| {
		std::fs::create_dir(dir.join(kind))?;
		std::fs::write(dir.join(kind).join(NAME), content)
	};
	write("rules", RULES)?;
	for (kind, content) in sections() {
		write(kind, content)?;
	}
	Ok(())
}

fn sections() -> impl Iterator<Item = (&'static str, &'static str)> {
	let kinds = [
		("keycodes", "xkb_keycodes "),
		("types", "xkb_types "),
		("compat", "xkb_compatibility "),
		("symbols", "xkb_symbols "),
	];
	kinds.into_iter().filter_map(|(kind, start)| {
		let section = &US[US.find(start)?..];
		let end = section.find("\n};")? + "\n};".len();
		Some((kind, &section[..end]))
	})
}

#[cfg(test)]
mod tests {
	use super::sections;

	#[test]
	fn the_built_in_keymap_has_all_sections() {
		let kinds: Vec<_> = sections().map(|(kind, _)| kind).collect();
		assert_eq!(kinds, ["keycodes", "types", "compat", "symbols"]);
		assert!(sections().all(|(_, content)| content.lines().count() > 10));
	}
}
