#![cfg(target_os = "linux")]

use std::fs::{create_dir_all, write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command as Process};

use app::{App, Frees};
use display::{Compositor, STEP};
use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use nix::unistd::{getgid, getuid};
use remowt_link_shared::window::{Command, Event, Image, VERSIONS, Versions, receive, send};

#[path = "display/app.rs"]
#[allow(dead_code)]
mod app;
#[allow(dead_code)]
mod display;

const DISPLAY: &str = "REMOWT_TEST_DISPLAY";
const DATA: &str = "REMOWT_TEST_DATA";
const APP: &str = "org.remowt.IconTest";
const OTHER_APP: &str = "org.remowt.OtherIconTest";
const SWITCH: &str = "switch";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const INDEX: &str = "[Icon Theme]
Directories=16x16/apps,64x64/apps,256x256/apps
[16x16/apps]
Size=16
[64x64/apps]
Size=64
[256x256/apps]
Size=256
";

fn png(content: &str) -> Vec<u8> {
	[PNG, content.as_bytes()].concat()
}

#[test]
#[ignore = "started by the other tests as an application's process"]
fn app_process() {
	let data = std::env::var_os(DATA).expect("set by the other test");
	let data = Path::new(&data);
	let theme = data.join("icons/hicolor");
	for size in ["16", "64", "256"] {
		let apps = theme.join(format!("{size}x{size}/apps"));
		create_dir_all(&apps).expect("created");
		write(apps.join("picture.png"), png(size)).expect("written");
	}
	write(theme.join("index.theme"), INDEX).expect("written");
	create_dir_all(data.join("applications")).expect("created");
	write(theme.join("64x64/apps/other.png"), png("other")).expect("written");
	for (app, icon) in [(APP, "picture"), (OTHER_APP, "other")] {
		let entry = format!("[Desktop Entry]\nName=Test\nIcon={icon}\n");
		write(data.join(format!("applications/{app}.desktop")), entry).expect("written");
	}

	let stream = UnixStream::connect(std::env::var_os(DISPLAY).expect("set")).expect("connected");
	let mut app = App::over(stream, app::Asks::Nothing);
	app.set_app_id(APP);
	app.until("the other app id is wanted", |_| data.join(SWITCH).exists());
	app.set_app_id(OTHER_APP);
	loop {
		app.step();
	}
}

struct Running(Child);

impl Running {
	fn start(compositor: &Compositor, data: &Path, sandboxed: bool) -> Self {
		let mut app = Process::new(std::env::current_exe().expect("test binary"));
		app.args(["--ignored", "--exact", "app_process"])
			.env(DISPLAY, compositor.dir.path().join(&compositor.display))
			.env(DATA, data)
			.env("XDG_DATA_DIRS", data);
		if sandboxed {
			let data = data.to_owned();
			let (uid, gid) = (getuid(), getgid());
			let maps = [
				("/proc/self/setgroups", "deny".to_owned()),
				("/proc/self/uid_map", format!("{uid} {uid} 1")),
				("/proc/self/gid_map", format!("{gid} {gid} 1")),
			];
			// SAFETY: the closure only makes system calls with what was allocated before.
			unsafe {
				app.pre_exec(move || {
					unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS)?;
					for (file, map) in &maps {
						write(file, map)?;
					}
					let (kind, none) = (Some("tmpfs"), None::<&str>);
					mount(kind, &data, kind, MsFlags::empty(), none)?;
					Ok(())
				});
			}
		}
		Self(app.spawn().expect("application"))
	}
}

impl Drop for Running {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

struct Viewer(UnixStream);

impl Viewer {
	fn join(compositor: &Compositor, versions: Versions) -> Self {
		let stream = UnixStream::connect(&compositor.socket).expect("connected");
		stream.set_read_timeout(Some(STEP)).expect("timeout");
		send(&mut &stream, &Command::Shows(vec![])).expect("sent");
		send(&mut &stream, &Command::Hello(versions)).expect("sent");
		Self(stream)
	}

	fn next(&mut self) -> Event {
		receive(&mut self.0).expect("an event in time")
	}

	fn found(&mut self) -> Image {
		loop {
			if let Some(image) = self.icon() {
				return image;
			}
		}
	}

	fn icon(&mut self) -> Option<Image> {
		let mut windows = Vec::new();
		loop {
			match self.next() {
				Event::Toplevel(toplevel) => windows.push(toplevel.id),
				Event::Icon(icon) => {
					assert!(windows.is_empty() || windows.contains(&icon.id));
					return icon.image;
				}
				_ => {}
			}
		}
	}
}

fn file(content: &str) -> Image {
	Image {
		mime_type: "image/png".to_owned(),
		data: png(content),
	}
}

#[test]
fn the_icon_comes_from_the_environment_of_the_application() {
	let compositor = Compositor::start(&["--windows"]);
	let mut viewer = Viewer::join(&compositor, VERSIONS);
	let data = tempfile::tempdir().expect("tempdir");
	let _app = Running::start(&compositor, data.path(), false);
	assert_eq!(viewer.found(), file("64"));
	let mut late = Viewer::join(&compositor, VERSIONS);
	assert_eq!(late.icon(), Some(file("64")));

	write(data.path().join(SWITCH), "").expect("written");
	assert_eq!(viewer.icon(), Some(file("other")));
	assert_eq!(late.icon(), Some(file("other")));
}

#[test]
fn the_icon_of_a_sandboxed_application_is_found_in_its_sandbox() {
	let compositor = Compositor::start(&["--windows"]);
	let mut viewer = Viewer::join(&compositor, VERSIONS);
	let data = tempfile::tempdir().expect("tempdir");
	let _app = Running::start(&compositor, data.path(), true);
	assert_eq!(viewer.found(), file("64"));
	assert!(!data.path().join("icons").exists());
}

#[test]
fn an_application_without_an_icon_is_reported_as_such() {
	let compositor = Compositor::start(&["--windows"]);
	let mut viewer = Viewer::join(&compositor, VERSIONS);
	let mut app = App::open(&compositor);
	app.set_app_id("org.remowt.NoSuchApp");
	app.step();
	assert_eq!(viewer.icon(), None);
}

#[test]
fn an_application_sets_changes_and_removes_its_icon() {
	let compositor = Compositor::start(&["--windows"]);
	let mut viewer = Viewer::join(&compositor, VERSIONS);
	let mut app = App::open(&compositor);
	app.step();
	assert_eq!(viewer.icon(), None);
	for (colour, straight, frees) in [
		([10, 20, 30, 255], [30, 20, 10, 255], Frees::IconThenBuffers),
		(
			[0, 64, 128, 128],
			[255, 127, 0, 128],
			Frees::BuffersThenIcon,
		),
		([1, 2, 3, 255], [3, 2, 1, 255], Frees::BuffersBeforeSetting),
	] {
		app.set_icon(&[(16, [1; 4]), (128, colour), (256, [1; 4])], frees);
		app.step();
		let image = viewer.icon().expect("an icon");
		assert_eq!(image.mime_type, "image/png");
		let decoder = png::Decoder::new(std::io::Cursor::new(&image.data[..]));
		let mut decoder = decoder.read_info().expect("a png");
		let mut pixels = vec![0; decoder.output_buffer_size().expect("small")];
		let info = decoder.next_frame(&mut pixels).expect("a picture");
		assert_eq!((info.width, info.height), (128, 128));
		assert!(pixels.chunks(4).all(|pixel| pixel == straight));
	}
	app.unset_icon();
	app.step();
	assert_eq!(viewer.icon(), None);
}

#[test]
fn a_viewer_of_version_5_gets_no_icons() {
	let compositor = Compositor::start(&["--windows"]);
	let versions = Versions {
		oldest: 4,
		newest: 5,
	};
	let mut old = Viewer::join(&compositor, versions);
	let mut new = Viewer::join(&compositor, VERSIONS);
	let mut app = App::open(&compositor);
	app.step();
	assert_eq!(new.icon(), None);
	drop(app);
	loop {
		match old.next() {
			Event::Icon(icon) => panic!("{icon:?}"),
			Event::Closed(_) => return,
			_ => {}
		}
	}
}
