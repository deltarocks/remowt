use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
	wl_buffer::WlBuffer,
	wl_callback::{self, WlCallback},
	wl_compositor::WlCompositor,
	wl_data_device::{self, WlDataDevice},
	wl_data_device_manager::WlDataDeviceManager,
	wl_data_offer::{self, WlDataOffer},
	wl_keyboard::{self, KeyState, WlKeyboard},
	wl_pointer::{self, ButtonState, WlPointer},
	wl_registry::WlRegistry,
	wl_seat::WlSeat,
	wl_shm::{Format, WlShm},
	wl_shm_pool::WlShmPool,
	wl_surface::WlSurface,
};
use wayland_client::{
	Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
	zwp_confined_pointer_v1::{self, ZwpConfinedPointerV1},
	zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
	zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
	zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
	zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols::xdg::decoration::zv1::client::{
	zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
	zxdg_toplevel_decoration_v1::{self, Mode, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
	xdg_popup::{self, XdgPopup},
	xdg_positioner::XdgPositioner,
	xdg_surface::{self, XdgSurface},
	xdg_toplevel::{self, XdgToplevel},
	xdg_wm_base::{self, XdgWmBase},
};

use wayland_protocols_misc::server_decoration::client::{
	org_kde_kwin_server_decoration::{Mode as KdeMode, OrgKdeKwinServerDecoration},
	org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManager,
};

use wayland_protocols::xdg::toplevel_icon::v1::client::{
	xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, xdg_toplevel_icon_v1::XdgToplevelIconV1,
};

use crate::display::{Compositor, STEP};

#[derive(Clone, Copy, PartialEq)]
pub enum Asks {
	Nothing,
	Xdg,
	Kde { own: bool },
}

#[derive(Clone, Copy, PartialEq)]
pub enum Frees {
	IconThenBuffers,
	BuffersThenIcon,
	BuffersBeforeSetting,
}

pub const OWN_SIZE: (i32, i32) = (200, 150);

#[derive(Debug, Clone, PartialEq)]
pub enum Did {
	Focused(bool),
	Key(u32, bool),
	Button(u32, bool),
	Moved(f64, f64),
	Relative(f64, f64),
	Constrained(bool),
	PopupAt(i32, i32),
	DrawsOwn(bool),
	Fullscreen(bool),
}

#[derive(Default)]
struct State {
	size: (i32, i32),
	drawn: (i32, i32),
	popup: Option<(WlSurface, bool)>,
	did: Vec<Did>,
	keymaps: usize,
	offered: Vec<String>,
	offer: Option<WlDataOffer>,
	draws: usize,
	fullscreen: bool,
}

pub struct App {
	queue: EventQueue<State>,
	state: State,
	shm: WlShm,
	shell: XdgWmBase,
	compositor: WlCompositor,
	surface: WlSurface,
	xdg: XdgSurface,
	pointer: WlPointer,
	constraints: ZwpPointerConstraintsV1,
	connection: Connection,
	toplevel: XdgToplevel,
	icons: Option<XdgToplevelIconManagerV1>,
	_keep: (WlKeyboard, ZwpRelativePointerV1, WlDataDevice),
}

impl App {
	pub fn open(compositor: &Compositor) -> Self {
		Self::open_asking(compositor, Asks::Nothing)
	}

	pub fn offers_kde_decorations(compositor: &Compositor) -> bool {
		let path = compositor.dir.path().join(&compositor.display);
		let stream = UnixStream::connect(path).expect("connected");
		let connection = Connection::from_socket(stream).expect("wayland");
		let (globals, _) = registry_queue_init::<State>(&connection).expect("globals");
		let name = OrgKdeKwinServerDecorationManager::interface().name;
		globals
			.contents()
			.with_list(|list| list.iter().any(|global| global.interface == name))
	}

	pub fn open_asking(compositor: &Compositor, asks: Asks) -> Self {
		let path = compositor.dir.path().join(&compositor.display);
		Self::over(UnixStream::connect(path).expect("connected"), asks)
	}

	pub fn over(stream: UnixStream, asks: Asks) -> Self {
		let connection = Connection::from_socket(stream).expect("wayland");
		let (globals, queue) = registry_queue_init::<State>(&connection).expect("globals");
		let qh = queue.handle();
		let compositor: WlCompositor = globals.bind(&qh, 4..=4, ()).expect("compositor");
		let shell: XdgWmBase = globals.bind(&qh, 1..=1, ()).expect("shell");
		let seat: WlSeat = globals.bind(&qh, 1..=5, ()).expect("seat");
		let relative: ZwpRelativePointerManagerV1 = globals.bind(&qh, 1..=1, ()).expect("relative");
		let clipboards: WlDataDeviceManager = globals.bind(&qh, 1..=3, ()).expect("clipboard");
		let surface = compositor.create_surface(&qh, ());
		let xdg = shell.get_xdg_surface(&surface, &qh, false);
		let toplevel = xdg.get_toplevel(&qh, ());
		match asks {
			Asks::Nothing => {}
			Asks::Xdg => {
				let manager: ZxdgDecorationManagerV1 =
					globals.bind(&qh, 1..=1, ()).expect("decorations");
				let decoration = manager.get_toplevel_decoration(&toplevel, &qh, ());
				decoration.set_mode(Mode::ClientSide);
			}
			Asks::Kde { own } => {
				let manager: OrgKdeKwinServerDecorationManager =
					globals.bind(&qh, 1..=1, ()).expect("decorations");
				let mode = if own {
					KdeMode::Client
				} else {
					KdeMode::Server
				};
				manager.create(&surface, &qh, ()).request_mode(mode);
			}
		}
		surface.commit();
		let pointer = seat.get_pointer(&qh, ());
		Self {
			state: State::default(),
			shm: globals.bind(&qh, 1..=1, ()).expect("shm"),
			shell,
			compositor,
			surface,
			xdg,
			constraints: globals.bind(&qh, 1..=1, ()).expect("constraints"),
			connection,
			toplevel,
			icons: globals.bind(&qh, 1..=1, ()).ok(),
			_keep: (
				seat.get_keyboard(&qh, ()),
				relative.get_relative_pointer(&pointer, &qh, ()),
				clipboards.get_data_device(&seat, &qh, ()),
			),
			pointer,
			queue,
		}
	}

	pub fn set_app_id(&self, app_id: &str) {
		self.toplevel.set_app_id(app_id.to_owned());
	}

	pub fn set_icon(&self, sides: &[(i32, [u8; 4])], frees: Frees) {
		let qh = self.queue.handle();
		let manager = self.icons.as_ref().expect("icons");
		let icon = manager.create_icon(&qh, ());
		let buffers: Vec<WlBuffer> = sides
			.iter()
			.map(|(side, bgra)| self.painted((*side, *side), *bgra, Format::Argb8888))
			.collect();
		for buffer in &buffers {
			icon.add_buffer(buffer, 1);
		}
		if frees == Frees::BuffersBeforeSetting {
			buffers.iter().for_each(WlBuffer::destroy);
		}
		manager.set_icon(&self.toplevel, Some(&icon));
		match frees {
			Frees::IconThenBuffers => {
				icon.destroy();
				buffers.iter().for_each(WlBuffer::destroy);
			}
			Frees::BuffersThenIcon => {
				buffers.iter().for_each(WlBuffer::destroy);
				icon.destroy();
			}
			Frees::BuffersBeforeSetting => icon.destroy(),
		}
		self.surface.commit();
	}

	pub fn unset_icon(&self) {
		let manager = self.icons.as_ref().expect("icons");
		manager.set_icon(&self.toplevel, None);
		self.surface.commit();
	}

	fn buffer(&self, size: (i32, i32)) -> WlBuffer {
		self.painted(size, [0xc0; 4], Format::Xrgb8888)
	}

	fn painted(&self, (width, height): (i32, i32), pixel: [u8; 4], format: Format) -> WlBuffer {
		let bytes = pixel.repeat((width * height) as usize);
		let file = std::fs::File::from(memfd_create("app", MFdFlags::empty()).expect("memfd"));
		file.write_all_at(&bytes, 0).expect("painted");
		let qh = self.queue.handle();
		let pool = self
			.shm
			.create_pool(file.as_fd(), bytes.len() as i32, &qh, ());
		pool.create_buffer(0, width, height, width * 4, format, &qh, ())
	}

	pub fn step(&mut self) {
		self.queue.roundtrip(&mut self.state).expect("roundtrip");
		let size = self.state.size;
		if size != self.state.drawn && size != (0, 0) {
			self.state.drawn = size;
			let buffer = self.buffer(size);
			self.surface.attach(Some(&buffer), 0, 0);
			self.surface.damage_buffer(0, 0, size.0, size.1);
			self.surface.commit();
		}
		if let Some((popup, configured)) = &mut self.state.popup
			&& std::mem::take(configured)
		{
			let popup = popup.clone();
			let buffer = self.buffer((40, 30));
			popup.attach(Some(&buffer), 0, 0);
			popup.damage_buffer(0, 0, 40, 30);
			popup.commit();
		}
		self.connection.flush().expect("flushed");
		std::thread::sleep(std::time::Duration::from_millis(2));
	}

	pub fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
		let deadline = Instant::now() + STEP;
		while !done(self) {
			assert!(Instant::now() < deadline, "{what}: {:?}", self.state.did);
			self.step();
		}
	}

	pub fn has_size(&mut self, size: (i32, i32)) {
		self.until(&format!("the size is {size:?}"), |app| {
			app.state.drawn == size
		});
	}

	pub fn sees(&mut self, wanted: &[Did]) {
		self.until(&format!("{wanted:?}"), |app| {
			let found = app
				.state
				.did
				.windows(wanted.len())
				.position(|w| w == wanted);
			if let Some(at) = found {
				app.state.did.drain(..at + wanted.len());
			}
			found.is_some()
		});
	}

	pub fn settles(&mut self) -> Vec<Did> {
		for _ in 0..25 {
			self.step();
		}
		std::mem::take(&mut self.state.did)
	}

	pub fn ask_to_draw(&mut self) -> usize {
		self.surface.frame(&self.queue.handle(), ());
		self.surface.commit();
		self.state.draws
	}

	pub fn may_draw(&self, asked: usize) -> bool {
		self.state.draws > asked
	}

	pub fn keymaps(&self) -> usize {
		self.state.keymaps
	}

	pub fn offered(&self) -> &[String] {
		&self.state.offered
	}

	pub fn paste(&self, mime_type: &str, to: OwnedFd) {
		let offer = self.state.offer.as_ref().expect("offered");
		offer.receive(mime_type.to_owned(), to.as_fd());
	}

	pub fn lock(&self) -> ZwpLockedPointerV1 {
		let qh = self.queue.handle();
		let lifetime = Lifetime::Persistent;
		self.constraints
			.lock_pointer(&self.surface, &self.pointer, None, lifetime, &qh, ())
	}

	pub fn confine(&self) -> ZwpConfinedPointerV1 {
		let qh = self.queue.handle();
		let lifetime = Lifetime::Persistent;
		self.constraints
			.confine_pointer(&self.surface, &self.pointer, None, lifetime, &qh, ())
	}

	pub fn open_popup(&mut self) {
		let qh = self.queue.handle();
		let positioner = self.shell.create_positioner(&qh, ());
		positioner.set_size(40, 30);
		positioner.set_anchor_rect(10, 10, 1, 1);
		let surface = self.compositor.create_surface(&qh, ());
		let xdg = self.shell.get_xdg_surface(&surface, &qh, true);
		xdg.get_popup(Some(&self.xdg), &positioner, &qh, ());
		surface.commit();
		self.state.popup = Some((surface, false));
	}
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore XdgToplevelIconManagerV1);
delegate_noop!(State: ignore XdgToplevelIconV1);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WlDataDeviceManager);
delegate_noop!(State: ignore XdgPositioner);
delegate_noop!(State: ignore ZxdgDecorationManagerV1);
delegate_noop!(State: ignore OrgKdeKwinServerDecorationManager);
delegate_noop!(State: ignore OrgKdeKwinServerDecoration);
delegate_noop!(State: ignore ZwpPointerConstraintsV1);
delegate_noop!(State: ignore ZwpRelativePointerManagerV1);

macro_rules! on {
	($proxy:ty, $data:ty, |$state:ident, $from:ident, $event:ident, $with:ident| $body:expr) => {
		impl Dispatch<$proxy, $data> for State {
			fn event(
				$state: &mut Self,
				$from: &$proxy,
				$event: <$proxy as Proxy>::Event,
				$with: &$data,
				_: &Connection,
				_: &QueueHandle<Self>,
			) {
				$body
			}
		}
	};
}

on!(
	ZxdgToplevelDecorationV1,
	(),
	|state, _from, event, _with| {
		if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
			let own = mode == WEnum::Value(Mode::ClientSide);
			if state.did.last() != Some(&Did::DrawsOwn(own)) {
				state.did.push(Did::DrawsOwn(own));
			}
		}
	}
);
on!(WlCallback, (), |state, _from, event, _with| {
	if let wl_callback::Event::Done { .. } = event {
		state.draws += 1;
	}
});
on!(
	WlRegistry,
	GlobalListContents,
	|_state, _from, _event, _with| {}
);
on!(XdgWmBase, (), |_state, shell, event, _with| {
	if let xdg_wm_base::Event::Ping { serial } = event {
		shell.pong(serial);
	}
});
on!(XdgSurface, bool, |state, xdg, event, popup| {
	if let xdg_surface::Event::Configure { serial } = event {
		xdg.ack_configure(serial);
		if let (true, Some((_, configured))) = (*popup, &mut state.popup) {
			*configured = true;
		}
	}
});
on!(XdgToplevel, (), |state, _from, event, _with| {
	if let xdg_toplevel::Event::Configure {
		width,
		height,
		states,
	} = event
	{
		let fullscreen =
			states.as_chunks::<4>().0.iter().any(|state| {
				u32::from_ne_bytes(*state) == u32::from(xdg_toplevel::State::Fullscreen)
			});
		if std::mem::replace(&mut state.fullscreen, fullscreen) != fullscreen {
			state.did.push(Did::Fullscreen(fullscreen));
		}
		state.size = match (width, height) {
			(0, 0) => OWN_SIZE,
			size => size,
		};
	}
});
on!(XdgPopup, (), |state, _from, event, _with| {
	if let xdg_popup::Event::Configure { x, y, .. } = event {
		state.did.push(Did::PopupAt(x, y));
	}
});
on!(WlKeyboard, (), |state, _from, event, _with| match event {
	wl_keyboard::Event::Keymap { .. } => state.keymaps += 1,
	wl_keyboard::Event::Enter { .. } => state.did.push(Did::Focused(true)),
	wl_keyboard::Event::Leave { .. } => state.did.push(Did::Focused(false)),
	wl_keyboard::Event::Key {
		key,
		state: pressed,
		..
	} => {
		let down = pressed == WEnum::Value(KeyState::Pressed);
		state.did.push(Did::Key(key, down));
	}
	_ => {}
});
on!(WlPointer, (), |state, _from, event, _with| match event {
	wl_pointer::Event::Enter {
		surface_x,
		surface_y,
		..
	}
	| wl_pointer::Event::Motion {
		surface_x,
		surface_y,
		..
	} => {
		state.did.push(Did::Moved(surface_x, surface_y));
	}
	wl_pointer::Event::Button {
		button,
		state: pressed,
		..
	} => {
		let down = pressed == WEnum::Value(ButtonState::Pressed);
		state.did.push(Did::Button(button, down));
	}
	_ => {}
});
on!(ZwpRelativePointerV1, (), |state, _from, event, _with| {
	if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event {
		state.did.push(Did::Relative(dx, dy));
	}
});
on!(ZwpLockedPointerV1, (), |state, _from, event, _with| {
	let locked = matches!(event, zwp_locked_pointer_v1::Event::Locked);
	state.did.push(Did::Constrained(locked));
});
on!(ZwpConfinedPointerV1, (), |state, _from, event, _with| {
	let confined = matches!(event, zwp_confined_pointer_v1::Event::Confined);
	state.did.push(Did::Constrained(confined));
});
on!(WlDataOffer, (), |state, _from, event, _with| {
	if let wl_data_offer::Event::Offer { mime_type } = event {
		state.offered.push(mime_type);
	}
});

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
			wl_data_device::Event::DataOffer { .. } => state.offered.clear(),
			wl_data_device::Event::Selection { id } => {
				if id.is_none() {
					state.offered.clear();
				}
				state.offer = id;
			}
			_ => {}
		}
	}

	event_created_child!(State, WlDataDevice, [
		wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
	]);
}
