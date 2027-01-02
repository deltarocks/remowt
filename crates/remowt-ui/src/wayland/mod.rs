use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::pipe2;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalList, registry_queue_init};
use wayland_client::protocol::{
	wl_compositor::WlCompositor, wl_data_device_manager::WlDataDeviceManager,
	wl_data_offer::WlDataOffer, wl_seat::WlSeat, wl_shm::WlShm, wl_subcompositor::WlSubcompositor,
	wl_subsurface::WlSubsurface, wl_surface::WlSurface,
};
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::viewporter::client::{
	wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::shell::client::{xdg_toplevel::XdgToplevel, xdg_wm_base::XdgWmBase};
use wayland_protocols_wlr::layer_shell::v1::client::{
	zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
	zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity},
};

use crate::keyboard::{Keyboard, Pressed};
use crate::paint::{Canvas, Color, Fonts, Size};
use crate::{App, Error, Flow, Input, shm};

mod events;

const NAMESPACE: &str = "remowt-prompt";
const DIM: Color = Color(0x8000_0000);
const MARGIN: f32 = 32.0;
const WINDOW: Size = Size {
	width: 800.0,
	height: 600.0,
};
const PASTE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_PASTE: u64 = 64 << 10;

static FONTS: Mutex<Option<Fonts>> = Mutex::new(None);

enum Shell {
	Layer,
	Window(XdgToplevel),
}

struct Offer {
	offer: WlDataOffer,
	mime_types: Vec<String>,
}

struct State {
	app: Box<dyn App>,
	qh: QueueHandle<State>,
	shm: WlShm,
	cursor_shapes: Option<WpCursorShapeManagerV1>,

	shell: Shell,
	backdrop: WlSurface,
	backdrop_viewport: Option<WpViewport>,
	dialog: WlSurface,
	dialog_viewport: Option<WpViewport>,
	subsurface: WlSubsurface,

	size: Option<Size>,
	scale: f32,
	fractional: bool,
	redraw: bool,
	bounds: Size,
	backdrop_drawn: bool,

	has_keyboard: bool,
	has_pointer: bool,
	keyboard: Keyboard,
	pointer: Option<(f32, f32)>,
	incoming: Option<Offer>,
	selection: Option<Offer>,
	paste: bool,

	done: bool,
	closed: bool,
}

pub fn show_prompt(app: Box<dyn App>, title: &str, cancelled: OwnedFd) -> Result<(), Error> {
	show(app, title, None, cancelled)
}

pub fn show_window(
	app: Box<dyn App>,
	title: &str,
	app_id: &str,
	cancelled: OwnedFd,
) -> Result<(), Error> {
	show(app, title, Some(app_id), cancelled)
}

fn show(
	app: Box<dyn App>,
	title: &str,
	window: Option<&str>,
	cancelled: OwnedFd,
) -> Result<(), Error> {
	let mut fonts = FONTS.lock().unwrap_or_else(|e| e.into_inner());
	if fonts.is_none() {
		*fonts = Some(Fonts::load()?);
	}
	let fonts = fonts.as_mut().expect("loaded above");

	let conn = Connection::connect_to_env()?;
	let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
	let mut state = State::open(app, title, window, &globals, &queue.handle())?;

	loop {
		queue.dispatch_pending(&mut state)?;
		if state.paste {
			state.paste = false;
			if let Some(text) = state.read_selection(&conn)? {
				state.input(Input::Text(text));
			}
		}
		if state.closed {
			return Err(Error::Closed);
		}
		if state.done {
			return Ok(());
		}
		if state.redraw {
			state.draw(fonts)?;
		}
		flush(&conn)?;

		let Some(reading) = conn.prepare_read() else {
			continue;
		};
		let timeout = state
			.keyboard
			.next_repeat()
			.map_or(PollTimeout::NONE, until);
		let mut fds = [
			PollFd::new(reading.connection_fd(), PollFlags::POLLIN),
			PollFd::new(cancelled.as_fd(), PollFlags::POLLIN),
		];
		match poll(&mut fds, timeout) {
			Ok(_) | Err(nix::errno::Errno::EINTR) => {}
			Err(e) => return Err(io::Error::from(e).into()),
		}
		let ready = |fd: &PollFd| fd.any().unwrap_or(false);
		if ready(&fds[1]) {
			return Err(Error::Cancelled);
		}
		if ready(&fds[0]) {
			match reading.read() {
				Ok(_) => {}
				Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
				Err(e) => return Err(e.into()),
			}
		} else {
			drop(reading);
		}
		for pressed in state.keyboard.repeated() {
			state.pressed(pressed);
		}
	}
}

fn until(at: Instant) -> PollTimeout {
	let left = at.saturating_duration_since(Instant::now()).as_millis() + 1;
	PollTimeout::try_from(left).unwrap_or(PollTimeout::MAX)
}

fn flush(conn: &Connection) -> Result<(), Error> {
	match conn.flush() {
		Ok(()) => Ok(()),
		Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
		Err(e) => Err(e.into()),
	}
}

impl State {
	fn open(
		app: Box<dyn App>,
		title: &str,
		window: Option<&str>,
		globals: &GlobalList,
		qh: &QueueHandle<Self>,
	) -> Result<Self, Error> {
		let compositor: WlCompositor = globals.bind(qh, 4..=6, ())?;
		let subcompositor: WlSubcompositor = globals.bind(qh, 1..=1, ())?;
		let shm: WlShm = globals.bind(qh, 1..=1, ())?;
		let seat: WlSeat = globals.bind(qh, 1..=7, ())?;
		let viewporter: Option<WpViewporter> = globals.bind(qh, 1..=1, ()).ok();
		let cursor_shapes = globals.bind(qh, 1..=1, ()).ok();
		if let Ok(manager) = globals.bind::<WlDataDeviceManager, _, _>(qh, 1..=3, ()) {
			manager.get_data_device(&seat, qh, ());
		}

		let backdrop = compositor.create_surface(qh, ());
		let dialog = compositor.create_surface(qh, ());
		let subsurface = subcompositor.get_subsurface(&dialog, &backdrop, qh, ());
		let viewport = |surface: &WlSurface| {
			viewporter
				.as_ref()
				.map(|viewporter| viewporter.get_viewport(surface, qh, ()))
		};
		let backdrop_viewport = viewport(&backdrop);
		let dialog_viewport = viewport(&dialog);
		let fractional = match globals.bind::<WpFractionalScaleManagerV1, _, _>(qh, 1..=1, ()) {
			Ok(manager) if viewporter.is_some() => {
				manager.get_fractional_scale(&backdrop, qh, ());
				true
			}
			_ => false,
		};

		let layer_shell = match window {
			Some(_) => None,
			None => globals.bind::<ZwlrLayerShellV1, _, _>(qh, 1..=4, ()).ok(),
		};
		let shell = match layer_shell {
			Some(layer_shell) => {
				let layer = layer_shell.get_layer_surface(
					&backdrop,
					None,
					Layer::Overlay,
					NAMESPACE.to_owned(),
					qh,
					(),
				);
				layer.set_anchor(Anchor::all());
				layer.set_exclusive_zone(-1);
				layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
				Shell::Layer
			}
			None => {
				let wm: XdgWmBase = globals.bind(qh, 1..=6, ())?;
				let toplevel = wm.get_xdg_surface(&backdrop, qh, ()).get_toplevel(qh, ());
				toplevel.set_title(title.to_owned());
				toplevel.set_app_id(window.unwrap_or(NAMESPACE).to_owned());
				Shell::Window(toplevel)
			}
		};
		backdrop.commit();

		Ok(Self {
			app,
			qh: qh.clone(),
			shm,
			cursor_shapes,
			shell,
			backdrop,
			backdrop_viewport,
			dialog,
			dialog_viewport,
			subsurface,
			size: None,
			scale: 1.0,
			fractional,
			redraw: false,
			bounds: WINDOW,
			backdrop_drawn: false,
			has_keyboard: false,
			has_pointer: false,
			keyboard: Keyboard::new(),
			pointer: None,
			incoming: None,
			selection: None,
			paste: false,
			done: false,
			closed: false,
		})
	}

	fn bounded(&mut self, width: i32, height: i32) {
		if width > 0 && height > 0 {
			self.bounds = Size {
				width: WINDOW.width.min(width as f32 + MARGIN * 2.0),
				height: WINDOW.height.min(height as f32 + MARGIN * 2.0),
			};
		}
	}

	fn configured(&mut self, size: Size) {
		self.size = Some(size);
		self.backdrop_drawn = false;
		self.redraw = true;
	}

	fn rescaled(&mut self, scale: f32) {
		if scale > 0.0 && scale != self.scale {
			self.scale = scale;
			self.redraw = true;
		}
	}

	fn input(&mut self, input: Input) {
		match self.app.input(input) {
			Flow::Idle => {}
			Flow::Redraw => self.redraw = true,
			Flow::Done => self.done = true,
		}
	}

	fn moved(&mut self, x: f32, y: f32) {
		self.pointer = Some((x, y));
		self.input(Input::PointerMoved { x, y });
	}

	fn pressed(&mut self, pressed: Pressed) {
		if self.done {
			return;
		}
		match pressed {
			Pressed::Input(input) => self.input(input),
			Pressed::Paste => self.paste = true,
		}
	}

	fn draw(&mut self, fonts: &mut Fonts) -> Result<(), Error> {
		let Some(screen) = self.size else {
			return Ok(());
		};
		self.redraw = false;
		let max = Size {
			width: (screen.width - MARGIN * 2.0).max(1.0),
			height: (screen.height - MARGIN * 2.0).max(1.0),
		};
		let size = self.app.layout(fonts, max).ok_or(Error::TooLarge)?;
		if size.width > max.width + 0.5 || size.height > max.height + 0.5 {
			return Err(Error::TooLarge);
		}
		let size = Size {
			width: size.width.min(max.width).ceil(),
			height: size.height.min(max.height).ceil(),
		};

		let mut canvas = Canvas::new(size, self.scale);
		self.app.draw(fonts, &mut canvas);
		let (width, height) = (canvas.width(), canvas.height());
		let buffer = shm::buffer(&self.shm, &self.qh, width, height, canvas.pixels())?;
		match &self.dialog_viewport {
			Some(viewport) => viewport.set_destination(size.width as i32, size.height as i32),
			None => self.dialog.set_buffer_scale(self.scale as i32),
		}
		self.dialog.attach(Some(&buffer), 0, 0);
		self.dialog.damage_buffer(0, 0, i32::MAX, i32::MAX);
		self.dialog.frame(&self.qh, self.app.span());
		self.dialog.commit();

		let position = match &self.shell {
			Shell::Layer => (
				(((screen.width - size.width) / 2.0) as i32) & !3,
				(((screen.height - size.height) / 2.0) as i32) & !3,
			),
			Shell::Window(toplevel) => {
				toplevel.set_min_size(size.width as i32, size.height as i32);
				toplevel.set_max_size(size.width as i32, size.height as i32);
				(0, 0)
			}
		};
		self.subsurface.set_position(position.0, position.1);
		match self.shell {
			Shell::Layer if self.backdrop_drawn => {}
			Shell::Layer => self.draw_backdrop(screen, DIM)?,
			Shell::Window(_) => self.draw_backdrop(size, Color(0))?,
		}
		self.backdrop.commit();
		Ok(())
	}

	fn draw_backdrop(&mut self, size: Size, color: Color) -> Result<(), Error> {
		let (width, height) = (size.width as usize, size.height as usize);
		let pixel = color.premultiplied(255);
		let buffer = match &self.backdrop_viewport {
			Some(viewport) => {
				viewport.set_destination(width as i32, height as i32);
				shm::buffer(&self.shm, &self.qh, 1, 1, &[pixel])?
			}
			None => {
				let pixels = vec![pixel; width * height];
				shm::buffer(&self.shm, &self.qh, width, height, &pixels)?
			}
		};
		self.backdrop.attach(Some(&buffer), 0, 0);
		self.backdrop.damage_buffer(0, 0, i32::MAX, i32::MAX);
		self.backdrop_drawn = true;
		Ok(())
	}

	fn read_selection(&self, conn: &Connection) -> Result<Option<String>, Error> {
		let Some(Offer { offer, mime_types }) = &self.selection else {
			return Ok(None);
		};
		let Some(mime_type) = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"]
			.into_iter()
			.find(|wanted| mime_types.iter().any(|offered| offered == wanted))
		else {
			return Ok(None);
		};
		let (reader, writer) = pipe2(OFlag::O_CLOEXEC).map_err(io::Error::from)?;
		offer.receive(mime_type.to_owned(), writer.as_fd());
		flush(conn)?;
		drop(writer);

		let deadline = Instant::now() + PASTE_TIMEOUT;
		let mut reader = File::from(reader).take(MAX_PASTE);
		let mut text = Vec::new();
		let mut chunk = [0; 4096];
		while Instant::now() < deadline {
			let mut fds = [PollFd::new(reader.get_ref().as_fd(), PollFlags::POLLIN)];
			match poll(&mut fds, until(deadline)) {
				Ok(0) => break,
				Ok(_) => {}
				Err(nix::errno::Errno::EINTR) => continue,
				Err(e) => return Err(io::Error::from(e).into()),
			}
			match reader.read(&mut chunk)? {
				0 => return Ok(String::from_utf8(text).ok()),
				n => text.extend_from_slice(&chunk[..n]),
			}
		}
		Ok(None)
	}
}
