#![cfg(target_os = "linux")]

use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use display::{Compositor, DIALOG, ENTER, HEIGHT, STEP, Viewer, WIDTH, shows};
use remowt_ui_prompt::desktop::DesktopPrompter;
use remowt_ui_prompt::{Prompt, Prompter as _};
use tokio::time::timeout;
use zbus::{OwnedVariant, Variant, connection, interface};

#[allow(dead_code)]
mod display;

const QUIET: Duration = Duration::from_millis(700);
const LETTER_A: u32 = 0x1e;
const BUS: &str = r#"<busconfig>
  <listen>unix:path=@socket@</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>"#;

struct Settings;

#[interface(name = "org.freedesktop.portal.Settings")]
impl Settings {
	fn read_one(&self, namespace: &str, key: &str) -> zbus::fdo::Result<OwnedVariant> {
		if (namespace, key) == ("org.gnome.desktop.interface", "enable-animations") {
			Ok(Variant::from(false).try_into().expect("no fds"))
		} else {
			Err(zbus::fdo::Error::Failed("not found".to_owned()))
		}
	}
}

fn frames_until_quiet(viewer: &mut Viewer) -> Vec<Vec<u32>> {
	let answer = std::thread::spawn(|| {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("runtime");
		let prompt = Prompt::new("Password: ").message("Authentication is required.");
		runtime.block_on(async {
			let prompter = DesktopPrompter::default();
			timeout(STEP, prompter.prompt_text(&prompt, false))
				.await
				.expect("in time")
				.expect("answered")
		})
	});
	let mut frames = Vec::new();
	viewer.request(true);
	while frames.is_empty() || !viewer.is_quiet(QUIET) {
		viewer.update();
		viewer.request(true);
		if shows(DIALOG)(&viewer.pixels) && frames.last() != Some(&viewer.pixels) {
			frames.push(viewer.pixels.clone());
		}
	}
	viewer.tap(LETTER_A);
	viewer.tap(ENTER);
	viewer.wait_until("the prompt is gone", |pixels| !shows(DIALOG)(pixels));
	assert_eq!(answer.join().expect("a prompt"), "a");
	frames
}

#[test]
fn the_label_rises_in_steps_unless_motion_is_reduced() {
	let compositor = Compositor::start(&["--vnc"]);
	// SAFETY: this is the only test in the process, and no other thread is running yet.
	unsafe {
		std::env::set_var("XDG_RUNTIME_DIR", compositor.dir.path());
		std::env::set_var("WAYLAND_DISPLAY", &compositor.display);
		std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
	}
	let mut viewer = Viewer::connect(&compositor.socket);
	viewer.request(false);
	assert_eq!(viewer.update(), WIDTH * HEIGHT);
	let moving = frames_until_quiet(&mut viewer);
	assert!(moving.len() > 2, "{} frames", moving.len());

	let config = compositor.dir.path().join("bus.conf");
	let socket = compositor.dir.path().join("session");
	let text = BUS.replace("@socket@", socket.to_str().expect("utf8"));
	std::fs::write(&config, text).expect("written");
	let mut bus = Command::new("dbus-daemon")
		.args(["--nofork", "--nopidfile", "--print-address=1"])
		.arg("--config-file")
		.arg(&config)
		.stdout(Stdio::piped())
		.spawn()
		.expect("dbus-daemon starts");
	let mut address = String::new();
	BufReader::new(bus.stdout.take().expect("piped"))
		.read_line(&mut address)
		.expect("an address");
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(1)
		.enable_all()
		.build()
		.expect("runtime");
	let _portal = runtime
		.block_on(
			connection::Builder::address(address.trim())
				.serve_at("/org/freedesktop/portal/desktop", Settings)
				.name("org.freedesktop.portal.Desktop")
				.build(),
		)
		.expect("a portal");
	// SAFETY: the prompt's threads have ended, and the portal's don't read the environment.
	unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", address.trim()) };
	let still = frames_until_quiet(&mut viewer);
	assert!(still.len() <= 2, "{} frames", still.len());
	bus.kill().expect("killed");
	bus.wait().expect("ended");
}
