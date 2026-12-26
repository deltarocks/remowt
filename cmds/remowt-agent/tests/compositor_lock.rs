#![cfg(target_os = "linux")]

use app::{App, Did};
use desktop::Desktop;
use display::{Compositor, HEIGHT, Viewer, WIDTH};

#[path = "display/app.rs"]
#[allow(dead_code)]
mod app;
#[path = "display/desktop.rs"]
mod desktop;
#[allow(dead_code)]
mod display;

const LEFT: u32 = 0x110;
const STILL: u16 = 0x7fff;
const SCREEN: (i32, i32) = (WIDTH as i32, HEIGHT as i32);

#[test]
#[ignore = "started by the other test as the viewer's process"]
fn viewer_process() {
	desktop::view();
}

#[test]
fn a_game_gets_the_mouse_over_vnc() {
	let compositor = Compositor::start(&["--vnc"]);
	let mut app = App::open(&compositor);
	app.has_size(SCREEN);
	let mut new = Viewer::connect(&compositor.socket);
	let mut old = Viewer::connect(&compositor.socket);
	new.know_relative();
	new.point(0, 100, 100);
	old.point(0, 100, 100);
	app.sees(&[Did::Moved(100.0, 100.0)]);

	let lock = app.lock();
	app.sees(&[Did::Constrained(true)]);
	new.wait_relative(true);
	new.point(0, STILL + 5, STILL - 700);
	app.sees(&[Did::Relative(5.0, -700.0)]);
	new.point(0, 300, 300);
	new.point(1, STILL, STILL);
	new.point(0, STILL, STILL);
	app.sees(&[Did::Button(LEFT, true), Did::Button(LEFT, false)]);
	old.point(0, 104, 90);
	app.sees(&[Did::Relative(4.0, -10.0)]);
	let moved = |did: &Did| matches!(did, Did::Moved(..));
	assert!(!app.settles().iter().any(moved));

	lock.destroy();
	app.settles();
	new.wait_relative(false);
	new.point(0, STILL + 5, STILL + 5);
	app.sees(&[Did::Moved(105.0, 105.0)]);
	new.point(0, 50, 60);
	app.sees(&[Did::Moved(50.0, 60.0)]);
}

#[test]
fn a_lock_over_vnc_ends_when_another_window_comes_up() {
	let compositor = Compositor::start(&["--vnc"]);
	let mut app = App::open(&compositor);
	app.has_size(SCREEN);
	let mut viewer = Viewer::connect(&compositor.socket);
	viewer.know_relative();
	viewer.point(0, 100, 100);
	app.sees(&[Did::Moved(100.0, 100.0)]);
	let _lock = app.lock();
	app.sees(&[Did::Constrained(true)]);
	let mut other = App::open(&compositor);
	other.has_size(SCREEN);
	app.sees(&[Did::Constrained(false)]);
	viewer.wait_relative(true);
	viewer.wait_relative(false);
}

#[test]
fn a_game_on_another_desktop_locks_the_local_pointer() {
	let remote = Compositor::start(&["--windows"]);
	let local = Compositor::start(&["--vnc"]);
	let _desktop = Desktop::view(&remote.socket, &local);
	let mut app = App::open(&remote);
	app.has_size(SCREEN);
	let mut viewer = Viewer::connect(&local.socket);
	viewer.know_relative();
	app.until("the pointer is in the window", |app| {
		viewer.point(0, 101, 100);
		viewer.point(0, 100, 100);
		app.settles().contains(&Did::Moved(100.0, 100.0))
	});

	let lock = app.lock();
	app.sees(&[Did::Constrained(true)]);
	viewer.wait_relative(true);
	viewer.point(0, STILL + 900, STILL - 7);
	app.sees(&[Did::Relative(900.0, -7.0)]);
	lock.destroy();
	app.settles();
	viewer.wait_relative(false);
	viewer.point(0, 50, 60);
	app.sees(&[Did::Moved(50.0, 60.0)]);
}
