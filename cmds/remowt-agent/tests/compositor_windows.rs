#![cfg(target_os = "linux")]

use desktop::Desktop;
use display::{Compositor, DIALOG, Viewer, answer_later_then_yes, ask_twice, shows};

#[path = "display/desktop.rs"]
mod desktop;
#[allow(dead_code)]
mod display;

#[test]
#[ignore = "started by the other test as the viewer's process"]
fn viewer_process() {
	desktop::view();
}

#[test]
fn a_window_is_shown_and_used_on_another_desktop() {
	let remote = Compositor::start(&["--windows"]);
	let local = Compositor::start(&["--vnc"]);
	// SAFETY: this is the only test in the process, and no other thread is running yet.
	unsafe {
		std::env::set_var("XDG_RUNTIME_DIR", remote.dir.path());
		std::env::set_var("WAYLAND_DISPLAY", &remote.display);
	}
	let desktop = Desktop::view(&remote.socket, &local);
	let mut viewer = Viewer::connect(&local.socket);
	viewer.request(false);
	viewer.update();

	let answers = ask_twice();
	answer_later_then_yes(&mut viewer);
	assert_eq!(answers.join().expect("prompts"), [2, 1]);

	let answers = ask_twice();
	viewer.wait_until("a prompt is shown", shows(DIALOG));
	drop(desktop);
	viewer.wait_until("the viewer took its windows along", |pixels| {
		!shows(DIALOG)(pixels)
	});
	let _desktop = Desktop::view(&remote.socket, &local);
	answer_later_then_yes(&mut viewer);
	assert_eq!(answers.join().expect("prompts"), [2, 1]);
}
