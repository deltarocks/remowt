#![cfg(target_os = "linux")]

use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use app::{App, Asks, Did, OWN_SIZE};
use display::{Compositor, STEP};
use remowt_link_shared::window::{
	Button, ClipboardContent, Command, Configure, DecorationMode, Decorations, DecorationsFor,
	Event, FIXED_UNIT, Key, Lead, Motion, Placed, PointerAt, PointerMode, PointerModeOf, Rect,
	Role, Size, VERSIONS, Versions, receive, send,
};

#[path = "display/app.rs"]
#[allow(dead_code)]
mod app;
#[allow(dead_code)]
mod display;

const LEFT: u32 = 0x110;
const KEY_A: u32 = 30;
const KEY_B: u32 = 48;
const KEY_SHIFT: u32 = 42;
const REST: Duration = Duration::from_millis(1100);
const TEXT: &str = "text/plain";

struct Person {
	stream: UnixStream,
	events: Receiver<Event>,
	seen: Vec<Event>,
	size: (u32, u32),
}

impl Person {
	fn join(compositor: &Compositor, role: Option<Role>, size: (u32, u32)) -> Self {
		Self::speaking(compositor, role, size, VERSIONS)
	}

	fn showing(compositor: &Compositor, windows: Vec<u32>, size: (u32, u32)) -> Self {
		let stream = UnixStream::connect(&compositor.socket).expect("connected");
		send(&mut &stream, &Command::Shows(windows)).expect("sent");
		Self::greet(stream, size, VERSIONS)
	}

	fn speaking(
		compositor: &Compositor,
		role: Option<Role>,
		size: (u32, u32),
		versions: Versions,
	) -> Self {
		let mut stream = UnixStream::connect(&compositor.socket).expect("connected");
		if let Some(role) = role {
			send(&mut stream, &Command::Role(role)).expect("sent");
		}
		Self::greet(stream, size, versions)
	}

	fn greet(mut stream: UnixStream, size: (u32, u32), versions: Versions) -> Self {
		send(&mut stream, &Command::Hello(versions)).expect("sent");
		let (seen, events) = channel();
		let mut from = stream.try_clone().expect("cloned");
		std::thread::spawn(move || {
			while let Ok(event) = receive::<Event>(&mut from) {
				if seen.send(event).is_err() {
					return;
				}
			}
		});
		Self {
			stream,
			events,
			seen: Vec::new(),
			size,
		}
	}

	fn send(&mut self, command: Command) {
		send(&mut self.stream, &command).expect("sent");
	}

	fn step(&mut self) {
		while let Ok(event) = self.events.try_recv() {
			match &event {
				Event::Toplevel(toplevel) => self.configure(toplevel.id),
				Event::Frame(frame) => self.send(Command::FrameShown(frame.id)),
				_ => {}
			}
			self.seen.push(event);
		}
	}

	fn configure(&mut self, id: u32) {
		let (width, height) = self.size;
		self.send(Command::Configure(Configure {
			id,
			size: Size { width, height },
			activated: true,
			maximized: false,
			fullscreen: false,
			resizing: false,
		}));
	}

	fn sees<T>(&mut self, app: &mut App, what: &str, found: impl Fn(&Event) -> Option<T>) -> T {
		let deadline = Instant::now() + STEP;
		loop {
			self.step();
			if let Some(at) = self.seen.iter().position(|event| found(event).is_some()) {
				let event = self.seen.drain(..=at).next_back().expect("found");
				return found(&event).expect("found");
			}
			assert!(Instant::now() < deadline, "{what}: {:?}", self.seen);
			app.step();
		}
	}

	fn sees_window(&mut self, app: &mut App) -> u32 {
		self.sees(app, "a window", |event| match event {
			Event::Toplevel(toplevel) => Some(toplevel.id),
			_ => None,
		})
	}

	fn sees_size(&mut self, app: &mut App, (width, height): (i32, i32)) {
		let size = Size {
			width: width as u32,
			height: height as u32,
		};
		self.sees(app, "a frame of that size", |event| match event {
			Event::Frame(frame) => (frame.size == size).then_some(()),
			_ => None,
		});
	}

	fn told(&mut self, app: &mut App, wanted: &Event) {
		self.sees(app, &format!("{wanted:?}"), |event| {
			(event == wanted).then_some(())
		});
	}

	fn hears_nothing(&mut self, app: &mut App, unwanted: impl Fn(&Event) -> bool) {
		app.settles();
		self.step();
		assert!(!self.seen.iter().any(unwanted), "{:?}", self.seen);
	}

	fn moves(&mut self, id: u32, x: i32, y: i32) {
		let unit = FIXED_UNIT as i32;
		self.send(Command::Pointer(PointerAt {
			id,
			x: x * unit,
			y: y * unit,
		}));
	}

	fn drags(&mut self, dx: i32, dy: i32) {
		let unit = FIXED_UNIT as i32;
		self.send(Command::Motion(Motion {
			dx: dx * unit,
			dy: dy * unit,
		}));
	}

	fn button(&mut self, down: bool) {
		self.send(Command::Button(Button { button: LEFT, down }));
	}

	fn click(&mut self) {
		self.button(true);
		self.button(false);
	}

	fn key(&mut self, key: u32, down: bool) {
		self.send(Command::Key(Key { key, down }));
	}

	fn tap(&mut self, key: u32) {
		self.key(key, true);
		self.key(key, false);
	}
}

fn leads(id: u32, leads: bool) -> Event {
	Event::Leads(Lead { id, leads })
}

fn mode(id: u32, mode: PointerMode) -> Event {
	Event::PointerMode(PointerModeOf { id, mode })
}

fn decorations(id: u32, mode: DecorationMode, own: bool) -> Event {
	Event::Decorations(Decorations { id, mode, own })
}

fn decorate(id: Option<u32>, mode: DecorationMode) -> Command {
	Command::Decorations(DecorationsFor { id, mode })
}

fn tapped(key: u32) -> [Did; 2] {
	[Did::Key(key, true), Did::Key(key, false)]
}

#[test]
fn a_window_follows_the_person_who_used_it_last() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	alice.told(&mut app, &leads(id, true));
	alice.sees_size(&mut app, (300, 200));

	let mut bob = Person::join(&compositor, Some(Role::Lead), (400, 250));
	assert_eq!(bob.sees_window(&mut app), id);
	bob.sees_size(&mut app, (300, 200));
	bob.moves(id, 5, 5);
	bob.hears_nothing(&mut app, |event| matches!(event, Event::Leads(_)));

	bob.click();
	bob.told(&mut app, &leads(id, true));
	alice.told(&mut app, &leads(id, false));
	bob.sees_size(&mut app, (400, 250));
	alice.sees_size(&mut app, (400, 250));

	drop(bob.stream.shutdown(std::net::Shutdown::Both));
	alice.told(&mut app, &leads(id, true));
	alice.sees_size(&mut app, (300, 200));
}

#[test]
fn an_assistant_uses_windows_and_a_watcher_does_not() {
	let compositor = Compositor::start(&["--windows"]);
	let mut app = App::open(&compositor);
	app.has_size(OWN_SIZE);
	let mut agent = Person::join(&compositor, Some(Role::Assist), (640, 480));
	let id = agent.sees_window(&mut app);
	agent.sees_size(&mut app, OWN_SIZE);
	agent.send(Command::Focus(id));
	agent.tap(KEY_A);
	app.sees(&tapped(KEY_A));

	let mut watcher = Person::join(&compositor, Some(Role::Watch), (640, 480));
	watcher.sees_window(&mut app);
	watcher.sees_size(&mut app, OWN_SIZE);
	app.settles();
	watcher.send(Command::Focus(id));
	watcher.moves(id, 10, 10);
	watcher.click();
	watcher.tap(KEY_B);
	watcher.send(Command::Close(id));
	assert_eq!(app.settles(), []);

	let mut alice = Person::join(&compositor, Some(Role::Lead), (300, 200));
	alice.told(&mut app, &leads(id, true));
	app.has_size((300, 200));
	agent.moves(id, 20, 20);
	agent.click();
	app.sees(&[Did::Button(LEFT, true), Did::Button(LEFT, false)]);
	agent.hears_nothing(&mut app, |event| matches!(event, Event::Leads(_)));
}

#[test]
fn everyone_types_into_the_window_they_focused() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut first = App::open(&compositor);
	let one = alice.sees_window(&mut first);
	let mut second = App::open(&compositor);
	let two = alice.sees_window(&mut second);
	let mut bob = Person::join(&compositor, None, (300, 200));
	bob.sees_window(&mut second);

	alice.send(Command::Focus(one));
	alice.key(KEY_SHIFT, true);
	first.sees(&[Did::Focused(true), Did::Key(KEY_SHIFT, true)]);
	bob.send(Command::Focus(two));
	assert_eq!(first.settles(), []);
	assert_eq!(second.settles(), []);

	bob.tap(KEY_B);
	first.sees(&[Did::Key(KEY_SHIFT, false), Did::Focused(false)]);
	second.sees(&[Did::Focused(true)]);
	second.sees(&tapped(KEY_B));

	alice.key(KEY_SHIFT, false);
	alice.tap(KEY_A);
	first.sees(&[Did::Focused(true)]);
	first.sees(&tapped(KEY_A));
	assert_eq!(second.settles(), [Did::Focused(false)]);

	alice.send(Command::Unfocus);
	first.sees(&[Did::Focused(false)]);
	second.sees(&[Did::Focused(true)]);
}

#[test]
fn everyone_types_with_their_own_layout() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	alice.send(Command::Focus(id));
	alice.tap(KEY_A);
	app.sees(&tapped(KEY_A));
	let before = app.keymaps();

	let mut bob = Person::join(&compositor, None, (300, 200));
	bob.sees_window(&mut app);
	bob.send(Command::Keymap(
		include_str!("../../../crates/remowt-compositor/assets/us.xkb").to_owned(),
	));
	bob.send(Command::Focus(id));
	app.settles();
	assert_eq!(app.keymaps(), before);
	bob.tap(KEY_B);
	app.until("bob's layout", |app| app.keymaps() == before + 1);
	bob.tap(KEY_B);
	app.sees(&tapped(KEY_B));
	app.sees(&tapped(KEY_B));
	assert_eq!(app.keymaps(), before + 1);
	alice.tap(KEY_A);
	app.until("alice's layout", |app| app.keymaps() == before + 2);
}

#[test]
fn the_pointer_belongs_to_one_person_at_a_time() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	let mut bob = Person::join(&compositor, None, (300, 200));
	bob.sees_window(&mut app);
	alice.sees_size(&mut app, (300, 200));

	alice.moves(id, 10, 10);
	alice.button(true);
	app.sees(&[Did::Moved(10.0, 10.0), Did::Button(LEFT, true)]);
	std::thread::sleep(REST);
	bob.moves(id, 50, 50);
	bob.click();
	assert_eq!(app.settles(), []);
	alice.moves(id, 12, 13);
	app.sees(&[Did::Relative(2.0, 3.0), Did::Moved(12.0, 13.0)]);
	alice.button(false);
	app.sees(&[Did::Button(LEFT, false)]);

	bob.moves(id, 60, 60);
	assert_eq!(app.settles(), []);
	bob.button(true);
	app.sees(&[Did::Moved(60.0, 60.0), Did::Button(LEFT, true)]);
	bob.button(false);
	std::thread::sleep(REST);
	alice.moves(id, 20, 20);
	app.sees(&[Did::Moved(20.0, 20.0)]);

	let mut agent = Person::join(&compositor, Some(Role::Assist), (300, 200));
	agent.sees_window(&mut app);
	agent.moves(id, 30, 30);
	agent.button(true);
	app.sees(&[Did::Moved(30.0, 30.0), Did::Button(LEFT, true)]);
	alice.moves(id, 40, 40);
	alice.button(true);
	app.sees(&[Did::Button(LEFT, false)]);
	app.sees(&[Did::Moved(40.0, 40.0), Did::Button(LEFT, true)]);
	agent.button(false);
	assert_eq!(app.settles(), []);
}

#[test]
fn a_lock_waits_for_the_person_and_ends_with_them() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	let mut bob = Person::join(&compositor, None, (300, 200));
	bob.sees_window(&mut app);
	alice.sees_size(&mut app, (300, 200));
	alice.send(Command::Focus(id));
	alice.moves(id, 10, 10);
	app.sees(&[Did::Moved(10.0, 10.0)]);

	let lock = app.lock();
	alice.told(&mut app, &mode(id, PointerMode::Locked));
	alice.moves(id, 11, 12);
	app.sees(&[Did::Relative(1.0, 2.0), Did::Moved(11.0, 12.0)]);
	bob.send(Command::PointerLocked(true));
	assert_eq!(app.settles(), []);

	alice.send(Command::PointerLocked(true));
	app.sees(&[Did::Constrained(true)]);
	alice.drags(500, -300);
	app.sees(&[Did::Relative(500.0, -300.0)]);
	alice.moves(id, 90, 90);
	std::thread::sleep(REST);
	bob.moves(id, 50, 50);
	bob.click();
	bob.drags(5, 5);
	assert_eq!(app.settles(), []);

	alice.send(Command::PointerLocked(false));
	app.sees(&[Did::Constrained(false)]);
	alice.send(Command::PointerLocked(true));
	app.sees(&[Did::Constrained(true)]);
	alice.send(Command::Unfocus);
	app.sees(&[Did::Constrained(false)]);
	alice.told(&mut app, &mode(id, PointerMode::Free));

	alice.send(Command::Focus(id));
	alice.told(&mut app, &mode(id, PointerMode::Locked));
	alice.send(Command::PointerLocked(true));
	app.sees(&[Did::Constrained(true)]);
	lock.destroy();
	alice.told(&mut app, &mode(id, PointerMode::Free));
	alice.moves(id, 20, 20);
	app.sees(&[Did::Moved(20.0, 20.0)]);
	bob.hears_nothing(&mut app, |event| matches!(event, Event::PointerMode(_)));
}

#[test]
fn a_confined_pointer_stays_in_its_window() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	alice.sees_size(&mut app, (300, 200));
	alice.send(Command::Focus(id));
	alice.moves(id, 10, 10);
	app.sees(&[Did::Moved(10.0, 10.0)]);
	let _confined = app.confine();
	app.sees(&[Did::Constrained(true)]);
	alice.moves(id, 500, -20);
	app.sees(&[Did::Relative(289.0, -10.0), Did::Moved(299.0, 0.0)]);
	alice.send(Command::PointerLeft);
	assert_eq!(app.settles(), []);
	alice.moves(id, 5, 5);
	app.sees(&[Did::Moved(5.0, 5.0)]);
	alice.send(Command::Unfocus);
	app.sees(&[Did::Constrained(false)]);
}

#[test]
fn popups_are_where_the_leader_puts_them() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	alice.sees_window(&mut app);
	alice.sees_size(&mut app, (300, 200));
	let mut bob = Person::join(&compositor, None, (300, 200));
	bob.sees_window(&mut app);

	app.open_popup();
	let popup = |event: &Event| match event {
		Event::Popup(popup) => Some(popup.id),
		_ => None,
	};
	let id = alice.sees(&mut app, "a popup", popup);
	assert_eq!(bob.sees(&mut app, "a popup", popup), id);
	let at = |x, y| Placed {
		id,
		rect: Rect {
			x,
			y,
			width: 40,
			height: 30,
		},
	};
	bob.send(Command::PopupPlaced(at(1, 1)));
	bob.send(Command::PopupDismissed(id));
	assert_eq!(app.settles(), []);
	alice.send(Command::PopupPlaced(at(70, 80)));
	app.sees(&[Did::PopupAt(70, 80)]);
	bob.told(&mut app, &Event::PopupPlaced(at(70, 80)));

	let mut late = Person::join(&compositor, Some(Role::Watch), (300, 200));
	late.told(&mut app, &Event::PopupPlaced(at(70, 80)));
}

#[test]
fn a_popup_without_a_leader_opens_by_itself() {
	let compositor = Compositor::start(&["--windows"]);
	let mut agent = Person::join(&compositor, Some(Role::Assist), (300, 200));
	let mut app = App::open(&compositor);
	agent.sees_window(&mut app);
	app.has_size(OWN_SIZE);
	app.open_popup();
	app.until("the popup is placed", |app| {
		app.settles()
			.iter()
			.any(|did| matches!(did, Did::PopupAt(..)))
	});
	agent.sees(&mut app, "its place", |event| {
		matches!(event, Event::PopupPlaced(_)).then_some(())
	});
}

#[test]
fn a_paste_asks_only_the_person_who_types() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	let mut bob = Person::join(&compositor, None, (300, 200));
	bob.sees_window(&mut app);
	alice.send(Command::Clipboard(vec!["alice/type".to_owned()]));
	alice.send(Command::Focus(id));
	app.until("alice's clipboard", |app| app.offered() == ["alice/type"]);

	bob.send(Command::Clipboard(vec![TEXT.to_owned()]));
	bob.send(Command::Focus(id));
	app.settles();
	assert_eq!(app.offered(), ["alice/type"]);
	bob.tap(KEY_B);
	app.until("bob's clipboard", |app| app.offered() == [TEXT]);

	let (mut pasted, to) = UnixStream::pair().expect("pair");
	app.paste(TEXT, to.into());
	let transfer = bob.sees(&mut app, "a question", |event| match event {
		Event::ClipboardWanted(request) => Some(request.transfer),
		_ => None,
	});
	for chunk in [b"from bob".to_vec(), Vec::new()] {
		bob.send(Command::ClipboardContent(ClipboardContent {
			transfer,
			chunk,
		}));
	}
	let mut content = String::new();
	pasted.read_to_string(&mut content).expect("pasted");
	assert_eq!(content, "from bob");
	alice.hears_nothing(&mut app, |event| matches!(event, Event::ClipboardWanted(_)));

	drop(bob.stream.shutdown(std::net::Shutdown::Both));
	app.until("bob took it along", |app| app.offered() != [TEXT]);
}

#[test]
fn an_older_viewer_hears_nothing_new() {
	let compositor = Compositor::start(&["--windows"]);
	let old = Versions {
		oldest: 4,
		newest: 4,
	};
	let mut alice = Person::speaking(&compositor, None, (300, 200), old);
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	alice.send(Command::Focus(id));
	alice.sees_size(&mut app, (300, 200));
	alice.moves(id, 10, 10);
	app.sees(&[Did::Moved(10.0, 10.0)]);
	let _lock = app.lock();
	alice.moves(id, 14, 10);
	app.sees(&[Did::Relative(4.0, 0.0)]);
	alice.hears_nothing(&mut app, |event| {
		matches!(event, Event::Leads(_) | Event::PointerMode(_))
	});
}

#[test]
fn a_viewer_that_shows_nothing_holds_nobody_up() {
	let compositor = Compositor::start(&["--windows"]);
	let _stuck = Person::join(&compositor, Some(Role::Watch), (300, 200));
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	for width in 300..320 {
		alice.size = (width, 200);
		alice.configure(id);
		alice.sees_size(&mut app, (width as i32, 200));
	}
}

#[test]
fn a_viewer_gets_and_leads_only_what_it_shows() {
	let compositor = Compositor::start(&["--windows"]);
	let frame = |event: &Event| matches!(event, Event::Frame(_));
	let mut alice = Person::join(&compositor, None, (300, 200));
	alice.send(Command::Shows(vec![]));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	app.has_size(OWN_SIZE);
	alice.hears_nothing(&mut app, frame);

	alice.send(Command::Shows(vec![id]));
	alice.told(&mut app, &leads(id, true));
	alice.sees_size(&mut app, (300, 200));

	let mut bob = Person::showing(&compositor, vec![], (400, 250));
	bob.sees_window(&mut app);
	alice.send(Command::Shows(vec![]));
	alice.told(&mut app, &leads(id, false));
	bob.hears_nothing(&mut app, frame);
	assert_eq!(app.settles(), []);
	app.has_size((300, 200));

	bob.send(Command::Shows(vec![id]));
	bob.told(&mut app, &leads(id, true));
	bob.sees_size(&mut app, (400, 250));
	alice.hears_nothing(&mut app, frame);
}

#[test]
fn an_unseen_window_still_draws_now_and_then() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::showing(&compositor, vec![], (300, 200));
	let mut app = App::open(&compositor);
	alice.sees_window(&mut app);
	app.has_size(OWN_SIZE);
	for _ in 0..2 {
		let asked = app.ask_to_draw();
		app.until("it may draw", |app| app.may_draw(asked));
	}
}

#[test]
fn a_role_changes_while_a_viewer_watches() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, Some(Role::Watch), (300, 200));
	let mut app = App::open(&compositor);
	let id = alice.sees_window(&mut app);
	app.has_size(OWN_SIZE);
	alice.send(Command::Focus(id));
	alice.tap(KEY_A);
	assert_eq!(app.settles(), []);

	alice.send(Command::Role(Role::Lead));
	alice.told(&mut app, &leads(id, true));
	app.has_size((300, 200));
	alice.key(KEY_SHIFT, true);
	app.sees(&[Did::Focused(true)]);
	app.sees(&[Did::Key(KEY_SHIFT, true)]);

	alice.send(Command::Role(Role::Watch));
	alice.told(&mut app, &leads(id, false));
	app.sees(&[Did::Key(KEY_SHIFT, false), Did::Focused(false)]);
	alice.tap(KEY_B);
	assert_eq!(app.settles(), []);
}

#[test]
fn an_application_that_follows_draws_a_title_only_when_asked() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open_asking(&compositor, Asks::Xdg);
	let id = alice.sees_window(&mut app);
	alice.told(&mut app, &decorations(id, DecorationMode::None, false));
	app.sees(&[Did::DrawsOwn(false)]);

	alice.send(decorate(Some(id), DecorationMode::Own));
	app.sees(&[Did::DrawsOwn(true)]);
	alice.told(&mut app, &decorations(id, DecorationMode::Own, true));
	alice.send(decorate(Some(id), DecorationMode::Hidden));
	app.sees(&[Did::DrawsOwn(false)]);
	alice.told(&mut app, &decorations(id, DecorationMode::Hidden, false));
	assert_eq!(app.settles(), []);
}

#[test]
fn a_title_that_an_application_insists_on_is_hidden_by_fullscreen() {
	let compositor = Compositor::start(&["--windows"]);
	let mut alice = Person::join(&compositor, None, (300, 200));
	for asks in [Asks::Nothing, Asks::Kde { own: true }] {
		let mut app = App::open_asking(&compositor, asks);
		let id = alice.sees_window(&mut app);
		alice.told(&mut app, &decorations(id, DecorationMode::None, true));
		alice.sees_size(&mut app, (300, 200));
		let mut agent = Person::join(&compositor, Some(Role::Assist), (300, 200));
		agent.told(&mut app, &decorations(id, DecorationMode::None, true));
		agent.send(decorate(Some(id), DecorationMode::Hidden));
		app.settles();

		alice.send(decorate(Some(id), DecorationMode::Hidden));
		app.sees(&[Did::Fullscreen(true)]);
		alice.told(&mut app, &decorations(id, DecorationMode::Hidden, false));
		agent.told(&mut app, &decorations(id, DecorationMode::Hidden, false));
		alice.size = (320, 200);
		alice.configure(id);
		app.has_size((320, 200));
		assert_eq!(app.settles(), []);
		alice.size = (300, 200);

		alice.send(decorate(Some(id), DecorationMode::None));
		app.sees(&[Did::Fullscreen(false)]);
		alice.told(&mut app, &decorations(id, DecorationMode::None, true));
	}
}

#[test]
fn a_session_can_have_a_mode_for_all_windows() {
	let compositor = Compositor::start(&["--windows"]);
	assert!(App::offers_kde_decorations(&compositor));
	let mut alice = Person::join(&compositor, None, (300, 200));
	let mut app = App::open_asking(&compositor, Asks::Kde { own: false });
	let id = alice.sees_window(&mut app);
	alice.told(&mut app, &decorations(id, DecorationMode::None, false));

	alice.send(decorate(None, DecorationMode::Hidden));
	alice.told(&mut app, &decorations(id, DecorationMode::Hidden, false));
	assert_eq!(app.settles(), []);
	let mut later = App::open(&compositor);
	alice.sees_window(&mut later);
	later.sees(&[Did::Fullscreen(true)]);

	alice.send(decorate(None, DecorationMode::Own));
	later.sees(&[Did::Fullscreen(false)]);
	assert!(!App::offers_kde_decorations(&compositor));
	let mut last = App::open_asking(&compositor, Asks::Xdg);
	alice.sees_window(&mut last);
	last.sees(&[Did::DrawsOwn(true)]);
}

#[test]
fn one_screen_keeps_the_titles_of_gtk() {
	let compositor = Compositor::start(&["--vnc"]);
	assert!(!App::offers_kde_decorations(&compositor));
}
