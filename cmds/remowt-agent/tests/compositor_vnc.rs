#![cfg(target_os = "linux")]

use std::os::unix::net::UnixStream;

use display::{Compositor, DIALOG, HEIGHT, Viewer, WIDTH, answer_later_then_yes, ask_twice, shows};

#[allow(dead_code)]
mod display;

#[test]
fn a_prompt_is_shown_and_answered_over_vnc() {
	let compositor = Compositor::start(&["--vnc"]);
	// SAFETY: this is the only test in the process, and no other thread is running yet.
	unsafe {
		std::env::set_var("XDG_RUNTIME_DIR", compositor.dir.path());
		std::env::set_var("WAYLAND_DISPLAY", &compositor.display);
	}
	drop(UnixStream::connect(&compositor.socket).expect("a probe connects and leaves"));

	let mut viewer = Viewer::connect(&compositor.socket);
	viewer.request(false);
	assert_eq!(viewer.update(), WIDTH * HEIGHT);
	assert_eq!(viewer.cursors, 1);
	assert!(!shows(DIALOG)(&viewer.pixels));

	let answers = ask_twice();
	answer_later_then_yes(&mut viewer);
	assert_eq!(answers.join().expect("prompts"), [2, 1]);
}
