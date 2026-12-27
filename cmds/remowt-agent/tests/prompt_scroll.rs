#![cfg(target_os = "linux")]

use std::time::Duration;

use display::{Compositor, DIALOG, ENTER, HEIGHT, STEP, Viewer, WIDTH, selects, shows};
use remowt_ui_prompt::desktop::DesktopPrompter;
use remowt_ui_prompt::{Prompt, Prompter as _};
use tokio::time::timeout;

#[allow(dead_code)]
mod display;

const PAGE_DOWN: u32 = 0xd1;
const QUIET: Duration = Duration::from_millis(300);

fn settle(viewer: &mut Viewer) {
	viewer.request(true);
	while !viewer.is_quiet(QUIET) {
		viewer.update();
		viewer.request(true);
	}
}

#[test]
fn a_long_command_has_to_be_scrolled_to_its_end() {
	let compositor = Compositor::start(&["--vnc"]);
	// SAFETY: this is the only test in the process, and no other thread is running yet.
	unsafe {
		std::env::set_var("XDG_RUNTIME_DIR", compositor.dir.path());
		std::env::set_var("WAYLAND_DISPLAY", &compositor.display);
	}
	let mut viewer = Viewer::connect(&compositor.socket);
	viewer.request(false);
	assert_eq!(viewer.update(), WIDTH * HEIGHT);
	let answer = std::thread::spawn(|| {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("runtime");
		let command = format!("run {}&& rm -rf /LAST", "argument ".repeat(400));
		let prompt = Prompt::new("Run this?").detail("Command", command);
		runtime.block_on(async {
			let prompter = DesktopPrompter::default();
			timeout(STEP, prompter.prompt_enum(&prompt, &["No", "Yes"])).await
		})
	});
	viewer.wait_until("the prompt is shown", selects);
	settle(&mut viewer);
	for _ in 0..10 {
		viewer.tap(ENTER);
	}
	let mut last = Vec::new();
	let mut pages = 0;
	while last != viewer.pixels {
		assert!(shows(DIALOG)(&viewer.pixels), "answered before the end");
		last.clone_from(&viewer.pixels);
		viewer.tap(PAGE_DOWN);
		settle(&mut viewer);
		pages += 1;
	}
	assert!(pages > 3, "{pages} pages");
	viewer.tap(ENTER);
	viewer.wait_until("the prompt is gone", |pixels| !shows(DIALOG)(pixels));
	let answer = answer.join().expect("a prompt").expect("in time");
	assert_eq!(answer.expect("answered"), 0);
}
