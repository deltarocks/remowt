use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};

use remowt_ui_prompt::desktop::DesktopPrompter;

use crate::display::Compositor;

const SOCKET: &str = "REMOWT_TEST_WINDOWS";

/// The body of the test `viewer_process`, which each file using [`Desktop`] has to have.
pub fn view() {
	let socket = std::env::var_os(SOCKET).expect("set by the other test");
	let stream = UnixStream::connect(socket).expect("connected");
	let mut decoder = Command::new("/proc/self/exe");
	decoder.args(["--ignored", "--exact", "decoder_process"]);
	remowt_viewer::show(stream, "far", DesktopPrompter::default(), decoder)
		.expect("the compositor left");
}

pub struct Desktop(Child);

impl Desktop {
	pub fn view(windows: &Path, local: &Compositor) -> Self {
		let child = Command::new(std::env::current_exe().expect("test binary"))
			.args(["--ignored", "--exact", "viewer_process"])
			.env(SOCKET, windows)
			.env("XDG_RUNTIME_DIR", local.dir.path())
			.env("WAYLAND_DISPLAY", &local.display)
			.spawn()
			.expect("viewer");
		Self(child)
	}
}

impl Drop for Desktop {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}
