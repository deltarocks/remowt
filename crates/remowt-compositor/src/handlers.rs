use std::os::fd::OwnedFd;

use remowt_link_shared::clipboard::sane_types;
use remowt_link_shared::window::{Event, Resize, Wish};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state};
use smithay::desktop::{
	PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy, Window,
	find_popup_root_surface, get_popup_toplevel_coords,
};
use smithay::input::pointer::{CursorImageStatus, CursorImageSurfaceData, Focus};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::calloop::Interest;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_shm::Format;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Resource as _};
use smithay::utils::Serial;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
	BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
	SurfaceAttributes, add_blocker, add_pre_commit_hook, get_parent, is_sync_subsurface,
	with_states,
};
use smithay::wayland::dmabuf::{
	DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf,
};
use smithay::wayland::fractional_scale::{FractionalScaleHandler, with_fractional_scale};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::wayland::selection::data_device::{
	ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
	set_data_device_focus,
};
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;
use smithay::wayland::shell::xdg::{
	PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState, with_buffer_contents};
use smithay::{
	delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_fractional_scale, delegate_output, delegate_pointer_constraints, delegate_relative_pointer, delegate_seat, delegate_shm,
	delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
};
use tracing::debug;

use crate::link::LinkId;
use crate::rfb::Cursor;
use crate::state::{ClientState, State};

const MAX_CURSOR: i32 = 256;

impl CompositorHandler for State {
	fn compositor_state(&mut self) -> &mut CompositorState {
		&mut self.compositor
	}

	fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
		&client
			.get_data::<ClientState>()
			.expect("every client is inserted with it")
			.compositor
	}

	fn new_surface(&mut self, surface: &WlSurface) {
		add_pre_commit_hook::<Self, _>(surface, |state, _, surface| {
			state.wait_for_gpu(surface);
		});
	}

	fn commit(&mut self, surface: &WlSurface) {
		on_commit_buffer_handler::<Self>(surface);
		if !is_sync_subsurface(surface) {
			let mut root = surface.clone();
			while let Some(parent) = get_parent(&root) {
				root = parent;
			}
			if let Some(window) = self.window(&root) {
				window.on_commit();
				if self.windows.is_none() {
					self.arrange(&window);
				}
			}
			self.window_committed(&root);
		}
		self.popups.commit(surface);
		if self.windows.is_none()
			&& let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
			&& !popup.is_initial_configure_sent()
			&& let Err(e) = popup.send_configure()
		{
			debug!("configuring a popup failed: {e}");
		}
		if self.cursor_surface.as_ref() == Some(surface) {
			self.update_cursor();
		}
		self.schedule();
	}
}

impl State {
	/// Holds back what is committed until the GPU has drawn it. Reading it would wait too, but
	/// with it everything else.
	fn wait_for_gpu(&self, surface: &WlSurface) {
		let dmabuf = with_states(surface, |states| {
			let mut attributes = states.cached_state.get::<SurfaceAttributes>();
			match &attributes.pending().buffer {
				Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).ok().cloned(),
				_ => None,
			}
		});
		let (Some(dmabuf), Some(client)) = (dmabuf, surface.client()) else {
			return;
		};
		let Ok((blocker, drawn)) = dmabuf.generate_blocker(Interest::READ) else {
			return;
		};
		let watched = self.handle.insert_source(drawn, move |_, _, state| {
			let display = state.display.clone();
			state
				.client_compositor_state(&client)
				.blocker_cleared(state, &display);
			Ok(())
		});
		if watched.is_ok() {
			add_blocker(surface, blocker);
		}
	}

	fn arrange(&mut self, window: &Window) {
		let Some(toplevel) = window.toplevel() else {
			return;
		};
		if !toplevel.is_initial_configure_sent() {
			if toplevel.parent().is_none() {
				self.fill(toplevel, xdg_toplevel::State::Maximized);
			}
			toplevel.send_configure();
			return;
		}
		let size = window.geometry().size;
		let centered = (
			((i32::from(self.size.0) - size.w) / 2).max(0),
			((i32::from(self.size.1) - size.h) / 2).max(0),
		)
			.into();
		if self.space.element_location(window) != Some(centered) {
			let above: Vec<Window> = self
				.space
				.elements()
				.skip_while(|w| *w != window)
				.skip(1)
				.cloned()
				.collect();
			self.space.map_element(window.clone(), centered, false);
			for window in above {
				self.space.raise_element(&window, false);
			}
		}
	}

	fn redescribe(&mut self, toplevel: &ToplevelSurface) {
		let windows = self.windows.as_ref();
		if windows.is_some_and(|w| w.id(toplevel.wl_surface()).is_some()) {
			self.describe(toplevel);
		}
	}

	fn wish(&mut self, toplevel: &ToplevelSurface, wish: Wish) -> bool {
		match &mut self.windows {
			Some(windows) => {
				windows.wish(toplevel.wl_surface(), wish);
				true
			}
			None => false,
		}
	}

	fn fill(&self, toplevel: &ToplevelSurface, how: xdg_toplevel::State) {
		let size = (i32::from(self.size.0), i32::from(self.size.1)).into();
		toplevel.with_pending_state(|state| {
			state.states.set(how);
			state.size = Some(size);
		});
	}

	fn unconstrain(&self, popup: &PopupSurface) {
		let kind = PopupKind::Xdg(popup.clone());
		let Some(window) = find_popup_root_surface(&kind)
			.ok()
			.and_then(|root| self.window(&root))
		else {
			return;
		};
		let (Some(mut target), Some(at)) = (
			self.space.output_geometry(&self.output),
			self.space.element_location(&window),
		) else {
			return;
		};
		target.loc -= get_popup_toplevel_coords(&kind) + at;
		popup.with_pending_state(|state| {
			state.geometry = state.positioner.get_unconstrained_geometry(target);
		});
	}

	fn update_cursor(&mut self) {
		let Some(surface) = &self.cursor_surface else {
			return;
		};
		let hotspot = with_states(surface, |states| {
			states
				.data_map
				.get::<CursorImageSurfaceData>()
				.map(|data| data.lock().expect("not poisoned").hotspot)
		})
		.unwrap_or_default();
		let buffer =
			with_renderer_surface_state(surface, |state| state.buffer().cloned()).flatten();
		let Some(buffer) = buffer else {
			self.set_cursor(Cursor::hidden());
			return;
		};
		let cursor = with_buffer_contents(&buffer, |data, len, layout| {
			let (width, height) = (layout.width, layout.height);
			if !(1..=MAX_CURSOR).contains(&width) || !(1..=MAX_CURSOR).contains(&height) {
				return None;
			}
			let opaque = match layout.format {
				Format::Argb8888 => 0,
				Format::Xrgb8888 => 0xff00_0000,
				_ => return None,
			};
			let mut pixels = Vec::with_capacity((width * height) as usize);
			for y in 0..height {
				for x in 0..width {
					let at = (layout.offset + y * layout.stride + x * 4) as usize;
					if at + 4 > len {
						return None;
					}
					// SAFETY: `at + 4` is within the `len` bytes of the pool.
					let bytes = unsafe { data.add(at).cast::<[u8; 4]>().read_unaligned() };
					pixels.push(u32::from_le_bytes(bytes) | opaque);
				}
			}
			Some(Cursor {
				width: width as u16,
				height: height as u16,
				hotspot: (
					hotspot.x.clamp(0, width - 1) as u16,
					hotspot.y.clamp(0, height - 1) as u16,
				),
				pixels,
			})
		});
		match cursor {
			Ok(Some(cursor)) => self.set_cursor(cursor),
			Ok(None) => debug!("an application's cursor can't be shown"),
			Err(e) => debug!("reading an application's cursor failed: {e}"),
		}
	}
}

impl XdgShellHandler for State {
	fn xdg_shell_state(&mut self) -> &mut XdgShellState {
		&mut self.xdg_shell
	}

	fn new_toplevel(&mut self, surface: ToplevelSurface) {
		if let Some(windows) = &mut self.windows {
			windows.add(surface.wl_surface().clone(), None);
		}
		let window = Window::new_wayland_window(surface);
		self.space.map_element(window.clone(), (0, 0), false);
		if self.windows.is_none() {
			self.activate(Some(&window));
		}
	}

	fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
		if let Some(window) = self.window(surface.wl_surface()) {
			self.space.unmap_elem(&window);
		}
		if let Some(windows) = &mut self.windows {
			windows.remove(surface.wl_surface());
			return;
		}
		let top = self.space.elements().next_back().cloned();
		self.activate(top.as_ref());
	}

	fn new_popup(&mut self, surface: PopupSurface, _: PositionerState) {
		self.unconstrain(&surface);
		if let Some(windows) = &mut self.windows {
			windows.add(surface.wl_surface().clone(), Some(surface.clone()));
		}
		if let Err(e) = self.popups.track_popup(PopupKind::Xdg(surface)) {
			debug!("tracking a popup failed: {e}");
		}
	}

	fn reposition_request(
		&mut self,
		surface: PopupSurface,
		positioner: PositionerState,
		token: u32,
	) {
		surface.with_pending_state(|state| {
			state.geometry = positioner.get_geometry();
			state.positioner = positioner;
		});
		self.unconstrain(&surface);
		if let Some(windows) = &mut self.windows
			&& windows.repositioned(&surface, token)
		{
			return;
		}
		surface.send_repositioned(token);
	}

	fn popup_destroyed(&mut self, surface: PopupSurface) {
		if let Some(windows) = &mut self.windows {
			windows.remove(surface.wl_surface());
		}
		self.schedule();
	}

	fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
		let Some(seat) = Seat::<Self>::from_resource(&seat) else {
			return;
		};
		if let Some(windows) = &mut self.windows {
			windows.grabbed(surface.wl_surface());
		}
		let kind = PopupKind::Xdg(surface);
		let Ok(root) = find_popup_root_surface(&kind) else {
			return;
		};
		let mut grab = match self.popups.grab_popup(root, kind, &seat, serial) {
			Ok(grab) => grab,
			Err(e) => {
				debug!("grabbing a popup failed: {e}");
				return;
			}
		};
		let previous = grab.previous_serial().unwrap_or(serial);
		if let Some(keyboard) = seat.get_keyboard() {
			if keyboard.is_grabbed() && !keyboard.has_grab(serial) && !keyboard.has_grab(previous) {
				grab.ungrab(PopupUngrabStrategy::All);
				return;
			}
			keyboard.set_focus(self, grab.current_grab(), serial);
			keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
		}
		if let Some(pointer) = seat.get_pointer() {
			if pointer.is_grabbed() && !pointer.has_grab(serial) && !pointer.has_grab(previous) {
				grab.ungrab(PopupUngrabStrategy::All);
				return;
			}
			pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
		}
	}

	fn title_changed(&mut self, surface: ToplevelSurface) {
		self.redescribe(&surface);
	}

	fn app_id_changed(&mut self, surface: ToplevelSurface) {
		self.redescribe(&surface);
	}

	fn parent_changed(&mut self, surface: ToplevelSurface) {
		self.redescribe(&surface);
	}

	fn move_request(&mut self, surface: ToplevelSurface, _: WlSeat, _: Serial) {
		if let Some(windows) = &self.windows {
			windows.dragged(surface.wl_surface(), Event::MoveWindow);
		}
	}

	fn resize_request(
		&mut self,
		surface: ToplevelSurface,
		_: WlSeat,
		_: Serial,
		edges: xdg_toplevel::ResizeEdge,
	) {
		if let Some(windows) = &self.windows {
			let edges = edges as u32 as u8;
			windows.dragged(surface.wl_surface(), |id| {
				Event::ResizeWindow(Resize { id, edges })
			});
		}
	}

	fn maximize_request(&mut self, surface: ToplevelSurface) {
		if !self.wish(&surface, Wish::Maximize) && surface.is_initial_configure_sent() {
			surface.send_configure();
		}
	}

	fn unmaximize_request(&mut self, surface: ToplevelSurface) {
		self.wish(&surface, Wish::Unmaximize);
	}

	fn minimize_request(&mut self, surface: ToplevelSurface) {
		self.wish(&surface, Wish::Minimize);
	}

	fn fullscreen_request(&mut self, surface: ToplevelSurface, _: Option<WlOutput>) {
		if self.wish(&surface, Wish::Fullscreen) {
			return;
		}
		self.fill(&surface, xdg_toplevel::State::Fullscreen);
		if surface.is_initial_configure_sent() {
			surface.send_configure();
		}
	}

	fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
		if self.wish(&surface, Wish::Unfullscreen) {
			return;
		}
		surface.with_pending_state(|state| {
			state.states.unset(xdg_toplevel::State::Fullscreen);
			if !state.states.contains(xdg_toplevel::State::Maximized) {
				state.size = None;
			}
		});
		if surface.is_initial_configure_sent() {
			surface.send_configure();
		}
	}
}

impl XdgDecorationHandler for State {
	fn new_decoration(&mut self, toplevel: ToplevelSurface) {
		toplevel.with_pending_state(|state| state.decoration_mode = Some(Mode::ServerSide));
	}

	fn request_mode(&mut self, toplevel: ToplevelSurface, _: Mode) {
		self.unset_mode(toplevel);
	}

	fn unset_mode(&mut self, toplevel: ToplevelSurface) {
		toplevel.with_pending_state(|state| state.decoration_mode = Some(Mode::ServerSide));
		if toplevel.is_initial_configure_sent() {
			toplevel.send_configure();
		}
	}
}

impl SeatHandler for State {
	type KeyboardFocus = WlSurface;
	type PointerFocus = WlSurface;
	type TouchFocus = WlSurface;

	fn seat_state(&mut self) -> &mut SeatState<Self> {
		&mut self.seats
	}

	fn cursor_image(&mut self, _: &Seat<Self>, image: CursorImageStatus) {
		match image {
			CursorImageStatus::Surface(surface) => {
				self.cursor_surface = Some(surface);
				self.update_cursor();
			}
			CursorImageStatus::Hidden => {
				self.cursor_surface = None;
				self.set_cursor(Cursor::hidden());
			}
			CursorImageStatus::Named(_) => {
				self.cursor_surface = None;
				self.set_cursor(Cursor::arrow());
			}
		}
	}

	fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
		let client = focused.and_then(|s| self.display.get_client(s.id()).ok());
		set_data_device_focus(&self.display, seat, client);
	}
}

impl BufferHandler for State {
	fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl ShmHandler for State {
	fn shm_state(&self) -> &ShmState {
		&self.shm
	}
}

impl DmabufHandler for State {
	fn dmabuf_state(&mut self) -> &mut DmabufState {
		&mut self.dmabuf
	}

	fn dmabuf_imported(&mut self, _: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
		if self.renderer.accepts(&dmabuf) {
			let _ = notifier.successful::<State>();
		} else {
			debug!(?dmabuf, "refused a buffer of the gpu");
			notifier.failed();
		}
	}
}

impl SelectionHandler for State {
	type SelectionUserData = LinkId;

	fn new_selection(
		&mut self,
		target: SelectionTarget,
		source: Option<SelectionSource>,
		_: Seat<Self>,
	) {
		if let (SelectionTarget::Clipboard, Some(windows)) = (target, &self.windows) {
			let types = source.map(|s| s.mime_types()).unwrap_or_default();
			windows.offer(sane_types(types));
		}
	}

	fn send_selection(
		&mut self,
		target: SelectionTarget,
		mime_type: String,
		application: OwnedFd,
		_: Seat<Self>,
		from: &LinkId,
	) {
		if let (SelectionTarget::Clipboard, Some(windows)) = (target, &mut self.windows) {
			windows.paste(*from, mime_type, application);
		}
	}
}

impl DataDeviceHandler for State {
	fn data_device_state(&self) -> &DataDeviceState {
		&self.data_device
	}
}

impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {}
impl OutputHandler for State {}

impl FractionalScaleHandler for State {
	fn new_fractional_scale(&mut self, surface: WlSurface) {
		let windows = self.windows.as_ref();
		let scale = windows.map_or(1.0, |windows| windows.scale_of(&surface));
		with_states(&surface, |states| {
			with_fractional_scale(states, |fractional| fractional.set_preferred_scale(scale));
		});
	}
}

delegate_compositor!(State);
delegate_shm!(State);
delegate_seat!(State);
delegate_data_device!(State);
delegate_output!(State);
delegate_xdg_shell!(State);
delegate_xdg_decoration!(State);
delegate_viewporter!(State);
delegate_fractional_scale!(State);
delegate_dmabuf!(State);
delegate_pointer_constraints!(State);
delegate_relative_pointer!(State);
