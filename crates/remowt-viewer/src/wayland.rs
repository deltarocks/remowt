use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use nix::errno::Errno;
use nix::fcntl::OFlag;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::pipe2;
use remowt_link_shared::clipboard::{Transfers, sane_types, send_content};
use remowt_link_shared::window::{
	Button, ClipboardContent, ClipboardRequest, Command, Configure, Cursor, DecorationMode,
	DecorationsFor, Event, FIXED_UNIT, Key, Locks, Motion, Placed, PointerAt, PointerMode,
	PointerModeOf, Popup, Rect, SCALE_UNIT, SHARED_SINCE, Scroll, Size, Toplevel, Wish,
};
use remowt_ui::keyboard::Keyboard;
use remowt_ui::shm;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
	wl_buffer::{self, WlBuffer},
	wl_callback::{self, WlCallback},
	wl_compositor::WlCompositor,
	wl_data_device::{self, WlDataDevice},
	wl_data_device_manager::WlDataDeviceManager,
	wl_data_offer::{self, WlDataOffer},
	wl_data_source::{self, WlDataSource},
	wl_keyboard::{self, KeyState, KeymapFormat, WlKeyboard},
	wl_pointer::{self, Axis, ButtonState, WlPointer},
	wl_registry::WlRegistry,
	wl_seat::{self, Capability, WlSeat},
	wl_shm::WlShm,
	wl_shm_pool::WlShmPool,
	wl_surface::{self, WlSurface},
};
use wayland_client::{
	Connection, Dispatch, Proxy as _, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
	wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
	wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
	zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
	zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
	zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
	zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols::wp::viewporter::client::{
	wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::decoration::zv1::client::{
	zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
	zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
	xdg_popup::{self, XdgPopup},
	xdg_positioner::{Anchor, ConstraintAdjustment, Gravity, XdgPositioner},
	xdg_surface::{self, XdgSurface},
	xdg_toplevel::{self, ResizeEdge, XdgToplevel},
	xdg_wm_base::{self, XdgWmBase},
};

use crate::consent::{Choice, Consent, Decision, Use};
use crate::{Drawing, Incoming};

const MAX_KEYMAP: u32 = 4 << 20;
const REPOSITION_SINCE: u32 = 3;
/// How long an application waits for its paste when the user went elsewhere after allowing it.
const FOCUS_PATIENCE: Duration = Duration::from_secs(30);
const FOCUS_CHECK: u16 = 1000;

struct Offer {
	offer: WlDataOffer,
	mime_types: Vec<String>,
}

enum Role {
	Toplevel {
		toplevel: XdgToplevel,
		decoration: Option<ZxdgToplevelDecorationV1>,
		configure: Configure,
	},
	Popup {
		popup: XdgPopup,
		at: Rect,
	},
}

struct Window {
	surface: WlSurface,
	viewport: Option<WpViewport>,
	fractional: Option<WpFractionalScaleV1>,
	xdg: XdgSurface,
	role: Role,
	parent: Option<u32>,
	configured: bool,
	waiting: bool,
	unshown: u32,
	showing: u32,
	size: Size,
	pixels: Size,
	content: Vec<u32>,
	damage: Vec<Rect>,
}

#[derive(Default)]
struct Scrolled {
	distance: f64,
	steps: i32,
}

struct Lock {
	id: u32,
	pointer: ZwpLockedPointerV1,
	relative: ZwpRelativePointerV1,
	active: bool,
}

struct State {
	host: String,
	commands: Sender<Command>,
	qh: QueueHandle<State>,
	compositor: WlCompositor,
	shm: WlShm,
	wm: XdgWmBase,
	seat: WlSeat,
	viewporter: Option<WpViewporter>,
	fractional: Option<WpFractionalScaleManagerV1>,
	decorations: Option<ZxdgDecorationManagerV1>,
	constraints: Option<ZwpPointerConstraintsV1>,
	relative_pointers: Option<ZwpRelativePointerManagerV1>,

	windows: HashMap<u32, Window>,
	scale: u32,

	keyboard: Option<WlKeyboard>,
	pointer: Option<WlPointer>,
	pointed: Option<u32>,
	entered: u32,
	pressed: Option<u32>,
	lock: Option<Lock>,
	scrolled: [Scrolled; 2],
	cursor: WlSurface,
	hotspot: (i32, i32),
	has_cursor: bool,
	token: u32,

	data_devices: Option<WlDataDeviceManager>,
	data_device: Option<WlDataDevice>,
	keys: Keyboard,
	focused: bool,
	questions: UnboundedSender<Use>,
	pasting: Consent,
	copying: Consent,
	/// Pastes that wait for an answer, or for the keyboard to come back after it.
	pastes: Vec<(ClipboardRequest, Instant)>,
	/// What the host copied last, until it is in the user's clipboard.
	offered: Vec<String>,
	copy_allowed: bool,
	incoming: Option<Offer>,
	selection: Option<WlDataOffer>,
	copied: Option<WlDataSource>,
	transfers: Transfers,
}

pub(crate) fn run(
	host: &str,
	version: u16,
	incoming: &Receiver<Incoming>,
	mut woken: &UnixStream,
	commands: Sender<Command>,
	questions: UnboundedSender<Use>,
) -> anyhow::Result<()> {
	let conn = Connection::connect_to_env().context("connecting to the local desktop")?;
	let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
	let qh = queue.handle();
	let compositor: WlCompositor = globals.bind(&qh, 4..=6, ())?;
	let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
	let fractional = match viewporter {
		Some(_) => globals.bind(&qh, 1..=1, ()).ok(),
		None => None,
	};
	let mut state = State {
		host: host.to_owned(),
		commands,
		cursor: compositor.create_surface(&qh, 0),
		compositor,
		shm: globals.bind(&qh, 1..=1, ())?,
		wm: globals.bind(&qh, 1..=6, ())?,
		seat: globals.bind(&qh, 1..=8, ())?,
		viewporter,
		fractional,
		decorations: globals.bind(&qh, 1..=1, ()).ok(),
		constraints: globals.bind(&qh, 1..=1, ()).ok(),
		relative_pointers: globals.bind(&qh, 1..=1, ()).ok(),
		windows: HashMap::new(),
		scale: SCALE_UNIT as u32,
		keyboard: None,
		pointer: None,
		pointed: None,
		entered: 0,
		pressed: None,
		lock: None,
		scrolled: Default::default(),
		hotspot: (0, 0),
		has_cursor: false,
		token: 0,
		data_devices: globals.bind(&qh, 1..=3, ()).ok(),
		data_device: None,
		keys: Keyboard::new(),
		focused: false,
		questions,
		pasting: Consent::default(),
		copying: Consent::default(),
		pastes: Vec::new(),
		offered: Vec::new(),
		copy_allowed: false,
		incoming: None,
		selection: None,
		copied: None,
		transfers: Transfers::default(),
		qh,
	};
	state.data_device = state
		.data_devices
		.as_ref()
		.map(|manager| manager.get_data_device(&state.seat, &state.qh, ()));
	if state.decorations.is_none() {
		warn!("the desktop draws no title bars, so windows don't show their host");
		if version >= SHARED_SINCE {
			state.send(Command::Decorations(DecorationsFor {
				id: None,
				mode: DecorationMode::Own,
			}));
		}
	}

	loop {
		queue.dispatch_pending(&mut state)?;
		loop {
			match incoming.try_recv() {
				Ok(Incoming::Event(event)) => state.event(event)?,
				Ok(Incoming::Draw(drawing)) => state.draw(drawing)?,
				Ok(Incoming::Answer(what, choice)) => state.answered(what, choice)?,
				Err(TryRecvError::Empty) => break,
				Ok(Incoming::Ended) | Err(TryRecvError::Disconnected) => return Ok(()),
			}
		}
		match conn.flush() {
			Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
			result => result?,
		}
		let Some(reading) = conn.prepare_read() else {
			continue;
		};
		let mut fds = [
			PollFd::new(reading.connection_fd(), PollFlags::POLLIN),
			PollFd::new(woken.as_fd(), PollFlags::POLLIN),
		];
		let timeout = if state.pastes.is_empty() || state.pasting.is_asking() {
			PollTimeout::NONE
		} else {
			PollTimeout::from(FOCUS_CHECK)
		};
		match poll(&mut fds, timeout) {
			Ok(_) | Err(Errno::EINTR) => {}
			Err(e) => return Err(e.into()),
		}
		if fds[0].any().unwrap_or(false) {
			match reading.read() {
				Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
				result => {
					result?;
				}
			}
		} else {
			drop(reading);
		}
		let _ = woken.read(&mut [0; 256]);
		if !state.pasting.is_asking() {
			state.refuse_pastes(|since| since.elapsed() > FOCUS_PATIENCE);
		}
	}
}

fn fixed(value: f64) -> i32 {
	(value * FIXED_UNIT).round() as i32
}

fn plain(title: &str) -> String {
	let reorders = |c| matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
	title
		.chars()
		.map(|c| {
			if c.is_control() || reorders(c) {
				char::REPLACEMENT_CHARACTER
			} else {
				c
			}
		})
		.collect()
}

fn side(value: u32) -> i32 {
	value.clamp(1, crate::MAX_SIDE) as i32
}

impl State {
	fn send(&self, command: Command) {
		let _ = self.commands.send(command);
	}

	fn event(&mut self, event: Event) -> anyhow::Result<()> {
		match event {
			Event::Hello(_) | Event::Frame(_) | Event::Leads(_) | Event::PopupPlaced(_) => {}
			Event::Decorations(_) | Event::Icon(_) => {}
			Event::PointerMode(mode) => self.pointer_mode(&mode),
			Event::Toplevel(toplevel) => self.toplevel(&toplevel),
			Event::Popup(popup) => self.popup(&popup),
			Event::PopupMoved(popup) => self.popup_moved(&popup),
			Event::Closed(id) => self.close(id),
			Event::Cursor(cursor) => self.show_cursor(&cursor)?,
			Event::MoveWindow(id) => {
				if let (Some(toplevel), Some(serial)) = (self.xdg_toplevel(id), self.pressed) {
					toplevel._move(&self.seat, serial);
				}
			}
			Event::ResizeWindow(resize) => {
				let edges = ResizeEdge::try_from(u32::from(resize.edges));
				if let (Some(toplevel), Some(serial), Ok(edges)) =
					(self.xdg_toplevel(resize.id), self.pressed, edges)
				{
					toplevel.resize(&self.seat, serial, edges);
				}
			}
			Event::Clipboard(mime_types) => self.copied(mime_types),
			Event::ClipboardWanted(request) => self.paste(request)?,
			Event::ClipboardContent(content) => {
				self.transfers.received(content.transfer, content.chunk);
			}
			Event::Wish(wish) => {
				if let Some(toplevel) = self.xdg_toplevel(wish.id) {
					match wish.wish {
						Wish::Maximize => toplevel.set_maximized(),
						Wish::Unmaximize => toplevel.unset_maximized(),
						Wish::Fullscreen => {
							debug!("not hiding the title of a window that asks for fullscreen");
						}
						Wish::Unfullscreen => toplevel.unset_fullscreen(),
						Wish::Minimize => toplevel.set_minimized(),
					}
				}
			}
		}
		Ok(())
	}

	fn pointer_mode(&mut self, wanted: &PointerModeOf) {
		self.unlock();
		if wanted.mode != PointerMode::Locked {
			return;
		}
		if let (Some(constraints), Some(relative), Some(pointer), Some(window)) = (
			&self.constraints,
			&self.relative_pointers,
			&self.pointer,
			self.windows.get(&wanted.id),
		) {
			let lifetime = Lifetime::Persistent;
			let surface = &window.surface;
			self.lock = Some(Lock {
				id: wanted.id,
				pointer: constraints.lock_pointer(surface, pointer, None, lifetime, &self.qh, ()),
				relative: relative.get_relative_pointer(pointer, &self.qh, ()),
				active: false,
			});
		}
	}

	fn unlock(&mut self) {
		if let Some(lock) = self.lock.take() {
			lock.pointer.destroy();
			lock.relative.destroy();
		}
	}

	fn xdg_toplevel(&self, id: u32) -> Option<&XdgToplevel> {
		match &self.windows.get(&id)?.role {
			Role::Toplevel { toplevel, .. } => Some(toplevel),
			Role::Popup { .. } => None,
		}
	}

	fn open(
		&mut self,
		id: u32,
		parent: Option<u32>,
		role: impl FnOnce(&Self, &XdgSurface) -> Role,
	) {
		let surface = self.compositor.create_surface(&self.qh, id);
		let xdg = self.wm.get_xdg_surface(&surface, &self.qh, id);
		let role = role(self, &xdg);
		surface.commit();
		let nothing = Size {
			width: 0,
			height: 0,
		};
		let window = Window {
			viewport: self
				.viewporter
				.as_ref()
				.map(|v| v.get_viewport(&surface, &self.qh, ())),
			fractional: self
				.fractional
				.as_ref()
				.map(|f| f.get_fractional_scale(&surface, &self.qh, ())),
			surface,
			xdg,
			role,
			parent,
			configured: false,
			waiting: false,
			unshown: 0,
			showing: 0,
			size: nothing.clone(),
			pixels: nothing,
			content: Vec::new(),
			damage: Vec::new(),
		};
		self.windows.insert(id, window);
	}

	fn toplevel(&mut self, described: &Toplevel) {
		let id = described.id;
		if !self.windows.contains_key(&id) {
			self.open(id, described.parent, |state, xdg| {
				let toplevel = xdg.get_toplevel(&state.qh, id);
				let decoration = state.decorations.as_ref().map(|decorations| {
					let decoration = decorations.get_toplevel_decoration(&toplevel, &state.qh, ());
					decoration.set_mode(Mode::ServerSide);
					decoration
				});
				state.describe(&toplevel, described);
				Role::Toplevel {
					toplevel,
					decoration,
					configure: Configure {
						id,
						size: Size {
							width: 0,
							height: 0,
						},
						activated: false,
						maximized: false,
						fullscreen: false,
						resizing: false,
					},
				}
			});
		} else if let Some(toplevel) = self.xdg_toplevel(id) {
			self.describe(toplevel, described);
		}
	}

	fn describe(&self, toplevel: &XdgToplevel, described: &Toplevel) {
		let limit = |size: &Size| {
			let side = |value: u32| value.min(crate::MAX_SIDE) as i32;
			(side(size.width), side(size.height))
		};
		toplevel.set_title(format!("[{}] {}", self.host, plain(&described.title)));
		toplevel.set_app_id(format!("remowt.{}.{}", self.host, described.app_id));
		toplevel.set_parent(described.parent.and_then(|id| self.xdg_toplevel(id)));
		let (min, max) = (limit(&described.min), limit(&described.max));
		let consistent = |min: i32, max: i32| max == 0 || min <= max;
		if consistent(min.0, max.0) && consistent(min.1, max.1) {
			toplevel.set_min_size(min.0, min.1);
			toplevel.set_max_size(max.0, max.1);
		}
	}

	fn positioner(&self, popup: &Popup) -> XdgPositioner {
		let positioner = self.wm.create_positioner(&self.qh, ());
		let anchor = &popup.anchor_rect;
		positioner.set_size(side(popup.size.width), side(popup.size.height));
		positioner.set_anchor_rect(anchor.x, anchor.y, side(anchor.width), side(anchor.height));
		if let Ok(anchor) = Anchor::try_from(u32::from(popup.anchor)) {
			positioner.set_anchor(anchor);
		}
		if let Ok(gravity) = Gravity::try_from(u32::from(popup.gravity)) {
			positioner.set_gravity(gravity);
		}
		positioner.set_constraint_adjustment(ConstraintAdjustment::from_bits_truncate(
			popup.adjustment.into(),
		));
		positioner.set_offset(popup.offset_x, popup.offset_y);
		positioner
	}

	fn popup(&mut self, described: &Popup) {
		let id = described.id;
		let Some(parent) = self.windows.get(&described.parent) else {
			self.send(Command::PopupDismissed(id));
			return;
		};
		let parent = parent.xdg.clone();
		self.open(id, Some(described.parent), |state, xdg| {
			let positioner = state.positioner(described);
			let popup = xdg.get_popup(Some(&parent), &positioner, &state.qh, id);
			positioner.destroy();
			if let (true, Some(serial)) = (described.grab, state.pressed) {
				popup.grab(&state.seat, serial);
			}
			Role::Popup {
				popup,
				at: described.anchor_rect.clone(),
			}
		});
	}

	fn popup_moved(&mut self, described: &Popup) {
		let Some(window) = self.windows.get(&described.id) else {
			return;
		};
		let Role::Popup { popup, at } = &window.role else {
			return;
		};
		if popup.version() >= REPOSITION_SINCE {
			let positioner = self.positioner(described);
			popup.reposition(&positioner, self.token);
			positioner.destroy();
			self.token = self.token.wrapping_add(1);
		} else {
			self.send(Command::PopupPlaced(Placed {
				id: described.id,
				rect: at.clone(),
			}));
		}
	}

	fn close(&mut self, id: u32) {
		let mut popups: Vec<u32> = self
			.windows
			.iter()
			.filter(|(_, w)| w.parent == Some(id) && matches!(w.role, Role::Popup { .. }))
			.map(|(id, _)| *id)
			.collect();
		popups.sort_unstable();
		for popup in popups.into_iter().rev() {
			self.close(popup);
		}
		let Some(window) = self.windows.remove(&id) else {
			return;
		};
		if self.lock.as_ref().is_some_and(|lock| lock.id == id) {
			self.unlock();
		}
		if self.pointed == Some(id) {
			self.pointed = None;
			self.send(Command::PointerLeft);
		}
		match window.role {
			Role::Toplevel {
				toplevel,
				decoration,
				..
			} => {
				if let Some(decoration) = decoration {
					decoration.destroy();
				}
				toplevel.destroy();
			}
			Role::Popup { popup, .. } => popup.destroy(),
		}
		window.xdg.destroy();
		if let Some(viewport) = window.viewport {
			viewport.destroy();
		}
		if let Some(fractional) = window.fractional {
			fractional.destroy();
		}
		window.surface.destroy();
	}

	fn draw(&mut self, drawing: Drawing) -> anyhow::Result<()> {
		let Some(window) = self.windows.get_mut(&drawing.id) else {
			return Ok(());
		};
		let stride = drawing.pixels.width as usize;
		if window.pixels != drawing.pixels {
			window.content = vec![0; stride * drawing.pixels.height as usize];
			window.pixels = drawing.pixels;
			window.damage.clear();
		}
		window.size = drawing.size;
		for (rect, content) in drawing.patches {
			let width = rect.width as usize;
			if width == 0 {
				continue;
			}
			for row in 0..rect.height as usize {
				let at = (rect.y as usize + row) * stride + rect.x as usize;
				content.copy_row(row, &mut window.content[at..at + width]);
			}
			window.damage.push(rect);
		}
		window.unshown += 1;
		self.present(drawing.id)
	}

	fn present(&mut self, id: u32) -> anyhow::Result<()> {
		let Some(window) = self.windows.get_mut(&id) else {
			return Ok(());
		};
		if !window.configured || window.waiting || window.unshown == 0 {
			return Ok(());
		}
		let (width, height) = (window.pixels.width as usize, window.pixels.height as usize);
		let buffer = shm::buffer(&self.shm, &self.qh, width, height, &window.content)?;
		match &window.viewport {
			Some(viewport) => {
				viewport.set_destination(side(window.size.width), side(window.size.height));
			}
			None => window
				.surface
				.set_buffer_scale((self.scale / SCALE_UNIT as u32).max(1) as i32),
		}
		window.surface.attach(Some(&buffer), 0, 0);
		for rect in window.damage.drain(..) {
			window
				.surface
				.damage_buffer(rect.x, rect.y, rect.width as i32, rect.height as i32);
		}
		window.surface.frame(&self.qh, id);
		window.surface.commit();
		window.waiting = true;
		window.showing = std::mem::take(&mut window.unshown);
		Ok(())
	}

	fn shown(&mut self, id: u32) {
		let Some(window) = self.windows.get_mut(&id) else {
			return;
		};
		window.waiting = false;
		for _ in 0..std::mem::take(&mut window.showing) {
			let _ = self.commands.send(Command::FrameShown(id));
		}
		if let Err(e) = self.present(id) {
			warn!("showing a window failed: {e}");
		}
	}

	fn show_cursor(&mut self, cursor: &Cursor) -> anyhow::Result<()> {
		let (width, height) = (usize::from(cursor.width), usize::from(cursor.height));
		if width == 0 || height == 0 || cursor.data.len() != width * height * 4 {
			debug!("ignoring a malformed cursor");
			return Ok(());
		}
		let pixels: Vec<u32> = cursor
			.data
			.as_chunks::<4>()
			.0
			.iter()
			.map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
			.collect();
		let buffer = shm::buffer(&self.shm, &self.qh, width, height, &pixels)?;
		self.cursor.attach(Some(&buffer), 0, 0);
		self.cursor.damage_buffer(0, 0, i32::MAX, i32::MAX);
		self.cursor.commit();
		self.hotspot = (cursor.hotspot_x.into(), cursor.hotspot_y.into());
		self.has_cursor = true;
		if self.pointed.is_some() {
			self.set_cursor();
		}
		Ok(())
	}

	fn set_cursor(&self) {
		if let (true, Some(pointer)) = (self.has_cursor, &self.pointer) {
			let (x, y) = self.hotspot;
			pointer.set_cursor(self.entered, Some(&self.cursor), x, y);
		}
	}

	fn ask(&self, what: Use) {
		let _ = self.questions.send(what);
	}

	fn copied(&mut self, mime_types: Vec<String>) {
		self.offered = sane_types(mime_types);
		self.copy_allowed = false;
		if self.offered.is_empty() {
			return;
		}
		match self.copying.request(self.focused, Instant::now()) {
			Decision::Allow => self.copy(),
			Decision::Ask => self.ask(Use::Copy),
			Decision::Wait => {}
			Decision::Refuse => debug!("the host may not replace the clipboard"),
		}
	}

	/// Makes what the host copied last the user's clipboard, or remembers to do so once a window
	/// has the keyboard, without which the desktop doesn't allow it.
	fn copy(&mut self) {
		self.copy_allowed = true;
		let (Some(manager), Some(device), Some(serial), true) = (
			&self.data_devices,
			&self.data_device,
			self.pressed,
			self.focused,
		) else {
			return;
		};
		self.copy_allowed = false;
		if self.offered.is_empty() {
			return;
		}
		let source = manager.create_data_source(&self.qh, ());
		for mime_type in std::mem::take(&mut self.offered) {
			source.offer(mime_type);
		}
		device.set_selection(Some(&source), serial);
		if let Some(previous) = self.copied.replace(source) {
			previous.destroy();
		}
	}

	fn paste(&mut self, request: ClipboardRequest) -> io::Result<()> {
		let now = Instant::now();
		match self.pasting.request(self.focused, now) {
			Decision::Allow => self.send_clipboard(request)?,
			Decision::Ask => {
				self.pastes.push((request, now));
				self.ask(Use::Paste);
			}
			Decision::Wait => self.pastes.push((request, now)),
			Decision::Refuse => self.send_nothing(&request),
		}
		Ok(())
	}

	fn send_nothing(&self, request: &ClipboardRequest) {
		debug!("the host may not read the clipboard");
		self.send(Command::ClipboardContent(ClipboardContent {
			transfer: request.transfer,
			chunk: Vec::new(),
		}));
	}

	fn send_clipboard(&self, request: ClipboardRequest) -> io::Result<()> {
		let Some(offer) = &self.selection else {
			self.send_nothing(&request);
			return Ok(());
		};
		let commands = self.commands.clone();
		let transfer = request.transfer;
		let (content, application) = pipe2(OFlag::O_CLOEXEC)?;
		offer.receive(request.mime_type, application.as_fd());
		send_content(content, move |chunk| {
			let content = ClipboardContent { transfer, chunk };
			commands.send(Command::ClipboardContent(content)).is_ok()
		});
		Ok(())
	}

	fn answered(&mut self, what: Use, choice: Choice) -> io::Result<()> {
		let now = Instant::now();
		match what {
			Use::Copy => {
				if self.copying.answered(choice, now) {
					self.copy();
				}
			}
			Use::Paste => {
				if self.pasting.answered(choice, now) {
					for (_, since) in &mut self.pastes {
						*since = now;
					}
					self.finish_pastes()?;
				} else {
					self.refuse_pastes(|_| true);
				}
			}
		}
		Ok(())
	}

	/// The prompt had the keyboard, and the desktop only gives the clipboard to who has it.
	fn finish_pastes(&mut self) -> io::Result<()> {
		if !self.focused || self.pasting.is_asking() {
			return Ok(());
		}
		for (request, _) in std::mem::take(&mut self.pastes) {
			self.send_clipboard(request)?;
		}
		Ok(())
	}

	fn refuse_pastes(&mut self, which: impl Fn(Instant) -> bool) {
		let (refused, kept) = std::mem::take(&mut self.pastes)
			.into_iter()
			.partition(|(_, since)| which(*since));
		self.pastes = kept;
		let refused: Vec<_> = refused;
		for (request, _) in refused {
			self.send_nothing(&request);
		}
	}

	fn shortcut(&mut self, key: u32) {
		match self.keys.control(key) {
			Some(('v', true)) => self.pasting.given(),
			Some(('c', true)) => {
				self.copying.given();
				self.copy();
			}
			// Only the copy that belongs to the shortcut is allowed by it.
			_ => self.copying.withdrawn(),
		}
	}

	fn pointer_at(&self, id: u32, x: f64, y: f64) {
		self.send(Command::Pointer(PointerAt {
			id,
			x: fixed(x),
			y: fixed(y),
		}));
	}

	fn rescaled(&mut self, scale: u32) {
		if scale != self.scale {
			self.scale = scale;
			self.send(Command::Scale(scale));
		}
	}

	fn axis(&mut self, axis: WEnum<Axis>) -> Option<&mut Scrolled> {
		match axis {
			WEnum::Value(Axis::VerticalScroll) => Some(&mut self.scrolled[0]),
			WEnum::Value(Axis::HorizontalScroll) => Some(&mut self.scrolled[1]),
			_ => None,
		}
	}

	fn scroll(&mut self) {
		for (horizontal, scrolled) in [false, true]
			.into_iter()
			.zip(std::mem::take(&mut self.scrolled))
		{
			if scrolled.distance != 0.0 || scrolled.steps != 0 {
				self.send(Command::Scroll(Scroll {
					horizontal,
					distance: fixed(scrolled.distance),
					steps: scrolled.steps,
				}));
			}
		}
	}
}

fn read_keymap(fd: OwnedFd, size: u32) -> io::Result<String> {
	if size > MAX_KEYMAP {
		return Err(io::Error::other("the keymap is too large"));
	}
	let mut keymap = vec![0; size as usize];
	File::from(fd).read_exact_at(&mut keymap, 0)?;
	while keymap.last() == Some(&0) {
		keymap.pop();
	}
	String::from_utf8(keymap).map_err(io::Error::other)
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlDataDeviceManager);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: ZwpPointerConstraintsV1);
delegate_noop!(State: ZwpRelativePointerManagerV1);
delegate_noop!(State: WpFractionalScaleManagerV1);
delegate_noop!(State: XdgPositioner);
delegate_noop!(State: ZxdgDecorationManagerV1);
delegate_noop!(State: ignore ZxdgToplevelDecorationV1);

impl Dispatch<WlRegistry, GlobalListContents> for State {
	fn event(
		_: &mut Self,
		_: &WlRegistry,
		_: <WlRegistry as wayland_client::Proxy>::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<ZwpLockedPointerV1, ()> for State {
	fn event(
		state: &mut Self,
		pointer: &ZwpLockedPointerV1,
		event: zwp_locked_pointer_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let active = matches!(event, zwp_locked_pointer_v1::Event::Locked);
		if let Some(lock) = state.lock.as_mut().filter(|lock| lock.pointer == *pointer) {
			lock.active = active;
			state.send(Command::PointerLocked(active));
		}
	}
}

impl Dispatch<ZwpRelativePointerV1, ()> for State {
	fn event(
		state: &mut Self,
		_: &ZwpRelativePointerV1,
		event: zwp_relative_pointer_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event
			&& state.lock.as_ref().is_some_and(|lock| lock.active)
		{
			let (dx, dy) = (fixed(dx), fixed(dy));
			state.send(Command::Motion(Motion { dx, dy }));
		}
	}
}

impl Dispatch<WlBuffer, ()> for State {
	fn event(
		_: &mut Self,
		buffer: &WlBuffer,
		event: wl_buffer::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_buffer::Event::Release = event {
			buffer.destroy();
		}
	}
}

impl Dispatch<WlCallback, u32> for State {
	fn event(
		state: &mut Self,
		_: &WlCallback,
		event: wl_callback::Event,
		id: &u32,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_callback::Event::Done { .. } = event {
			state.shown(*id);
		}
	}
}

impl Dispatch<WlSurface, u32> for State {
	fn event(
		state: &mut Self,
		_: &WlSurface,
		event: wl_surface::Event,
		id: &u32,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_surface::Event::PreferredBufferScale { factor } = event
			&& state.fractional.is_none()
			&& state.windows.contains_key(id)
		{
			state.rescaled(factor.max(1) as u32 * SCALE_UNIT as u32);
		}
	}
}

impl Dispatch<WpFractionalScaleV1, ()> for State {
	fn event(
		state: &mut Self,
		_: &WpFractionalScaleV1,
		event: wp_fractional_scale_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
			state.rescaled(scale);
		}
	}
}

impl Dispatch<XdgWmBase, ()> for State {
	fn event(
		_: &mut Self,
		wm: &XdgWmBase,
		event: xdg_wm_base::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_wm_base::Event::Ping { serial } = event {
			wm.pong(serial);
		}
	}
}

impl Dispatch<XdgSurface, u32> for State {
	fn event(
		state: &mut Self,
		xdg: &XdgSurface,
		event: xdg_surface::Event,
		id: &u32,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let xdg_surface::Event::Configure { serial } = event else {
			return;
		};
		xdg.ack_configure(serial);
		let Some(window) = state.windows.get_mut(id) else {
			return;
		};
		let command = match &window.role {
			Role::Toplevel { configure, .. } => Command::Configure(configure.clone()),
			Role::Popup { at, .. } => Command::PopupPlaced(Placed {
				id: *id,
				rect: at.clone(),
			}),
		};
		if window.configured && !window.content.is_empty() {
			window.surface.commit();
		}
		window.configured = true;
		state.send(command);
		if let Err(e) = state.present(*id) {
			warn!("showing a window failed: {e}");
		}
	}
}

impl Dispatch<XdgToplevel, u32> for State {
	fn event(
		state: &mut Self,
		_: &XdgToplevel,
		event: xdg_toplevel::Event,
		id: &u32,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			xdg_toplevel::Event::Configure {
				width,
				height,
				states,
			} => {
				let Some(Role::Toplevel { configure, .. }) =
					state.windows.get_mut(id).map(|w| &mut w.role)
				else {
					return;
				};
				let states: Vec<_> = states
					.as_chunks::<4>()
					.0
					.iter()
					.map(|s| u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
					.filter_map(|s| xdg_toplevel::State::try_from(s).ok())
					.collect();
				let has = |wanted| states.contains(&wanted);
				*configure = Configure {
					id: *id,
					size: Size {
						width: width.max(0) as u32,
						height: height.max(0) as u32,
					},
					activated: has(xdg_toplevel::State::Activated),
					maximized: has(xdg_toplevel::State::Maximized),
					fullscreen: has(xdg_toplevel::State::Fullscreen),
					resizing: has(xdg_toplevel::State::Resizing),
				};
			}
			xdg_toplevel::Event::Close => state.send(Command::Close(*id)),
			_ => {}
		}
	}
}

impl Dispatch<XdgPopup, u32> for State {
	fn event(
		state: &mut Self,
		_: &XdgPopup,
		event: xdg_popup::Event,
		id: &u32,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			xdg_popup::Event::Configure {
				x,
				y,
				width,
				height,
			} => {
				if let Some(Role::Popup { at, .. }) = state.windows.get_mut(id).map(|w| &mut w.role)
				{
					*at = Rect {
						x,
						y,
						width: width.max(0) as u32,
						height: height.max(0) as u32,
					};
				}
			}
			xdg_popup::Event::PopupDone => {
				state.close(*id);
				state.send(Command::PopupDismissed(*id));
			}
			_ => {}
		}
	}
}

impl Dispatch<WlSeat, ()> for State {
	fn event(
		state: &mut Self,
		seat: &WlSeat,
		event: wl_seat::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		let wl_seat::Event::Capabilities {
			capabilities: WEnum::Value(capabilities),
		} = event
		else {
			return;
		};
		if capabilities.contains(Capability::Keyboard) && state.keyboard.is_none() {
			state.keyboard = Some(seat.get_keyboard(qh, ()));
		}
		if capabilities.contains(Capability::Pointer) && state.pointer.is_none() {
			state.pointer = Some(seat.get_pointer(qh, ()));
		}
	}
}

impl Dispatch<WlKeyboard, ()> for State {
	fn event(
		state: &mut Self,
		_: &WlKeyboard,
		event: wl_keyboard::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_keyboard::Event::Keymap {
				format: WEnum::Value(KeymapFormat::XkbV1),
				fd,
				size,
			} => match read_keymap(fd, size) {
				Ok(keymap) => {
					state.keys.load(keymap.as_bytes());
					state.send(Command::Keymap(keymap));
				}
				Err(e) => warn!("reading the keymap failed: {e}"),
			},
			wl_keyboard::Event::Enter {
				serial, surface, ..
			} => {
				if let Some(id) = surface.data::<u32>() {
					state.focused = true;
					state.pressed = Some(serial);
					state.send(Command::Focus(*id));
					if state.copy_allowed {
						state.copy();
					}
					if let Err(e) = state.finish_pastes() {
						warn!("pasting failed: {e}");
					}
				}
			}
			wl_keyboard::Event::Leave { .. } => {
				state.focused = false;
				state.send(Command::Unfocus);
			}
			wl_keyboard::Event::Key {
				serial,
				key,
				state: WEnum::Value(pressed @ (KeyState::Pressed | KeyState::Released)),
				..
			} => {
				let down = pressed == KeyState::Pressed;
				if down {
					state.pressed = Some(serial);
					state.shortcut(key);
				}
				state.send(Command::Key(Key { key, down }));
			}
			wl_keyboard::Event::Modifiers {
				mods_depressed,
				mods_latched,
				mods_locked,
				group,
				..
			} => {
				state
					.keys
					.modifiers(mods_depressed, mods_latched, mods_locked, group);
				state.send(Command::Locks(Locks {
					modifiers: mods_locked,
					layout: group,
				}));
			}
			_ => {}
		}
	}
}

impl Dispatch<WlPointer, ()> for State {
	fn event(
		state: &mut Self,
		pointer: &WlPointer,
		event: wl_pointer::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_pointer::Event::Enter {
				serial,
				surface,
				surface_x,
				surface_y,
			} => {
				state.entered = serial;
				state.pointed = surface.data::<u32>().copied();
				state.set_cursor();
				if let Some(id) = state.pointed {
					state.pointer_at(id, surface_x, surface_y);
				}
			}
			wl_pointer::Event::Leave { .. } => {
				if state.pointed.take().is_some() {
					state.send(Command::PointerLeft);
				}
			}
			wl_pointer::Event::Motion {
				surface_x,
				surface_y,
				..
			} => {
				if let Some(id) = state.pointed {
					state.pointer_at(id, surface_x, surface_y);
				}
			}
			wl_pointer::Event::Button {
				serial,
				button,
				state: WEnum::Value(pressed),
				..
			} => {
				let down = pressed == ButtonState::Pressed;
				if down {
					state.pressed = Some(serial);
				}
				state.send(Command::Button(Button { button, down }));
			}
			wl_pointer::Event::Axis { axis, value, .. } => {
				if let Some(scrolled) = state.axis(axis) {
					scrolled.distance += value;
				}
				if pointer.version() < wl_pointer::EVT_FRAME_SINCE {
					state.scroll();
				}
			}
			wl_pointer::Event::AxisDiscrete { axis, discrete } => {
				if let Some(scrolled) = state.axis(axis) {
					scrolled.steps += discrete * 120;
				}
			}
			wl_pointer::Event::AxisValue120 { axis, value120 } => {
				if let Some(scrolled) = state.axis(axis) {
					scrolled.steps += value120;
				}
			}
			wl_pointer::Event::Frame => state.scroll(),
			_ => {}
		}
	}
}

impl Dispatch<WlDataDevice, ()> for State {
	fn event(
		state: &mut Self,
		_: &WlDataDevice,
		event: wl_data_device::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_data_device::Event::DataOffer { id } => {
				state.incoming = Some(Offer {
					offer: id,
					mime_types: Vec::new(),
				});
			}
			wl_data_device::Event::Selection { id } => {
				let offered = state.incoming.take();
				let selected = offered.filter(|offer| Some(&offer.offer) == id.as_ref());
				let mime_types = match &selected {
					Some(selected) => selected.mime_types.clone(),
					None => Vec::new(),
				};
				if let Some(old) =
					std::mem::replace(&mut state.selection, selected.map(|s| s.offer))
				{
					old.destroy();
				}
				state.pasting.withdrawn();
				if state.copied.is_none() {
					state.send(Command::Clipboard(mime_types));
				}
			}
			_ => {}
		}
	}

	event_created_child!(State, WlDataDevice, [
		wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
	]);
}

impl Dispatch<WlDataOffer, ()> for State {
	fn event(
		state: &mut Self,
		offer: &WlDataOffer,
		event: wl_data_offer::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_data_offer::Event::Offer { mime_type } = event
			&& let Some(incoming) = &mut state.incoming
			&& incoming.offer.id() == offer.id()
		{
			incoming.mime_types.push(mime_type);
		}
	}
}

impl Dispatch<WlDataSource, ()> for State {
	fn event(
		state: &mut Self,
		source: &WlDataSource,
		event: wl_data_source::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_data_source::Event::Send { mime_type, fd }
				if state.copied.as_ref() == Some(source) =>
			{
				if let Some(transfer) = state.transfers.start(fd) {
					state.send(Command::ClipboardWanted(ClipboardRequest {
						transfer,
						mime_type,
					}));
				}
			}
			wl_data_source::Event::Cancelled => {
				if state.copied.take_if(|copied| copied == source).is_some() {
					source.destroy();
				}
			}
			_ => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::plain;

	#[test]
	fn a_title_cannot_reorder_its_prefix() {
		assert_eq!(plain("a\u{202e}b\nc"), "a\u{fffd}b\u{fffd}c");
	}
}
