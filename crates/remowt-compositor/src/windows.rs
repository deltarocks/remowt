use std::collections::BTreeSet;
use std::os::fd::OwnedFd;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::unistd::pipe2;
use remowt_link_shared::clipboard::{Transfers, sane_types, send_content};
use remowt_link_shared::window::{
	ClipboardContent, ClipboardRequest, Command, Configure, Cursor as WireCursor, Event,
	FIXED_UNIT, MAX_VIDEOS, Popup, Rect as WireRect, SCALE_UNIT, Size as WireSize, Toplevel, Wish,
	WishFor,
};
use remowt_video::CODEC;
use smithay::backend::allocator::Fourcc;
use smithay::backend::input::{Axis, AxisSource, ButtonState};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::surface::{
	WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::backend::renderer::{Bind as _, Offscreen as _};
use smithay::desktop::utils::{send_frames_surface_tree, under_from_surface_tree};
use smithay::desktop::{PopupKind, PopupManager, WindowSurfaceType, find_popup_root_surface};
use smithay::input::keyboard::Layout;
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent};
use smithay::output::{Output, Scale as OutputScale};
use smithay::reexports::pixman::Image;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as Xdg;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Size, Transform};
use smithay::wayland::compositor::{
	TraversalAction, send_surface_state, with_states, with_surface_tree_downward,
};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::selection::data_device::{
	clear_data_device_selection, current_data_device_selection_userdata,
	request_data_device_client_selection, set_data_device_selection,
};
use smithay::wayland::shell::xdg::{
	PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgToplevelSurfaceData,
};
use tracing::{debug, error, warn};

use crate::link::{Drawing, FromLink, LinkId, ToLink, VideoPart};
use crate::motion::{Motion, Plan};
use crate::renderer::CpuRenderer;
use crate::rfb::{Cursor, Rect};
use crate::state::State;

const MAX_SIDE: i32 = 16384;
const LOCK: u32 = 1 << 1;
const NUM_LOCK: u32 = 1 << 4;

struct Drawn {
	framebuffer: Image<'static, 'static>,
	damage: OutputDamageTracker,
	pixels: Size<i32, Physical>,
	size: WireSize,
	fresh: bool,
}

struct PopupView {
	surface: PopupSurface,
	grab: bool,
	repositioned: Option<u32>,
}

struct View {
	id: u32,
	surface: WlSurface,
	popup: Option<PopupView>,
	described: Option<Toplevel>,
	announced: bool,
	wishes: Vec<Wish>,
	dirty: bool,
	motion: Motion,
	drawn: Option<Drawn>,
}

impl View {
	fn ready(&self) -> bool {
		self.wanted() && (self.dirty || self.motion.has_inexact())
	}

	fn wanted(&self) -> bool {
		self.announced && self.motion.has_room()
	}

	fn settles_at(&self) -> Option<Instant> {
		self.motion
			.settles_at()
			.filter(|_| self.wanted() && !self.dirty)
	}

	fn forget(&mut self) {
		self.described = None;
		self.announced = false;
		self.motion = Motion::default();
		self.drawn = None;
		self.dirty = true;
	}
}

pub struct Windows {
	link: Option<(LinkId, Sender<ToLink>)>,
	next: u32,
	views: Vec<View>,
	pub scale: f64,
	keys: BTreeSet<u32>,
	buttons: BTreeSet<u32>,
	transfers: Transfers,
	/// Whether the viewer decodes the videos made here.
	video: bool,
}

impl Windows {
	pub fn new() -> Self {
		Self {
			link: None,
			next: 1,
			views: Vec::new(),
			scale: 1.0,
			keys: BTreeSet::new(),
			buttons: BTreeSet::new(),
			transfers: Transfers::default(),
			video: false,
		}
	}

	pub fn paste(&mut self, mime_type: String, application: OwnedFd) {
		if self.link.is_some()
			&& let Some(transfer) = self.transfers.start(application)
		{
			self.event(Event::ClipboardWanted(ClipboardRequest {
				transfer,
				mime_type,
			}));
		}
	}

	pub fn watched(&self) -> bool {
		self.link.is_some()
	}

	pub fn has_ready(&self) -> bool {
		self.views.iter().any(View::ready)
	}

	/// When a video has stood still for long enough, if nothing changes until then.
	pub fn settles_at(&self) -> Option<Instant> {
		self.views.iter().filter_map(View::settles_at).min()
	}

	fn send(&self, message: ToLink) {
		if let Some((_, link)) = &self.link {
			let _ = link.send(message);
		}
	}

	fn draw(&self, id: u32, drawn: &Drawn, plan: Plan, motion: &mut Motion) {
		let stride = drawn.framebuffer.stride() / 4;
		let (width, height) = (drawn.pixels.w as u32, drawn.pixels.h as u32);
		// SAFETY: the image owns `stride * height` pixels, and nothing draws to it here.
		let contents = unsafe {
			std::slice::from_raw_parts(drawn.framebuffer.data(), stride * height as usize)
		};
		motion.sent(Instant::now(), plan.video.is_some(), &plan.exact);
		self.send(ToLink::Draw(Drawing {
			id,
			size: drawn.size.clone(),
			pixels: WireSize { width, height },
			video: match plan.video {
				Some(video) => VideoPart::Encode {
					content: video.rect.copy(contents, stride),
					video,
				},
				None if motion.is_video() => VideoPart::Unchanged,
				None => VideoPart::None,
			},
			patches: plan
				.exact
				.into_iter()
				.map(|rect| (rect, rect.copy(contents, stride)))
				.collect(),
			feedback: motion.feedback.clone(),
		}));
	}

	pub fn event(&self, event: Event) {
		self.send(ToLink::Event(event));
	}

	pub fn cursor(&self, cursor: &Cursor) {
		self.event(Event::Cursor(WireCursor {
			width: cursor.width,
			height: cursor.height,
			hotspot_x: cursor.hotspot.0,
			hotspot_y: cursor.hotspot.1,
			data: cursor
				.pixels
				.iter()
				.flat_map(|p| p.to_le_bytes())
				.collect::<Vec<u8>>(),
		}));
	}

	fn view(&mut self, surface: &WlSurface) -> Option<&mut View> {
		self.views.iter_mut().find(|v| v.surface == *surface)
	}

	fn by_id(&self, id: u32) -> Option<&View> {
		self.views.iter().find(|v| v.id == id)
	}

	pub fn id(&self, surface: &WlSurface) -> Option<u32> {
		self.views
			.iter()
			.find(|v| v.surface == *surface && v.announced)
			.map(|v| v.id)
	}

	pub fn add(&mut self, surface: WlSurface, popup: Option<PopupSurface>) {
		let id = self.next;
		self.next += 1;
		self.views.push(View {
			id,
			surface,
			popup: popup.map(|surface| PopupView {
				surface,
				grab: false,
				repositioned: None,
			}),
			described: None,
			announced: false,
			wishes: Vec::new(),
			dirty: true,
			motion: Motion::default(),
			drawn: None,
		});
	}

	pub fn remove(&mut self, surface: &WlSurface) {
		let Some(at) = self.views.iter().position(|v| v.surface == *surface) else {
			return;
		};
		let view = self.views.remove(at);
		if view.announced {
			self.event(Event::Closed(view.id));
		}
	}

	pub fn grabbed(&mut self, surface: &WlSurface) {
		if let Some(popup) = self.view(surface).and_then(|v| v.popup.as_mut()) {
			popup.grab = true;
		}
	}

	pub fn wish(&mut self, surface: &WlSurface, wish: Wish) {
		let Some(view) = self.view(surface) else {
			return;
		};
		if view.announced {
			let id = view.id;
			self.event(Event::Wish(WishFor { id, wish }));
		} else {
			view.wishes.push(wish);
		}
	}

	pub fn repositioned(&mut self, surface: &PopupSurface, token: u32) -> bool {
		let Some(view) = self.view(surface.wl_surface()) else {
			return false;
		};
		if !view.announced {
			return false;
		}
		let id = view.id;
		let grab = view.popup.as_mut().is_some_and(|popup| {
			popup.repositioned = Some(token);
			popup.grab
		});
		match self.describe_popup(id, surface, grab) {
			Some(popup) => {
				self.event(Event::PopupMoved(popup));
				true
			}
			None => false,
		}
	}

	fn describe_popup(&self, id: u32, surface: &PopupSurface, grab: bool) -> Option<Popup> {
		let parent = self.id(&surface.get_parent_surface()?)?;
		let PositionerState {
			rect_size,
			anchor_rect,
			anchor_edges,
			gravity,
			constraint_adjustment,
			offset,
			..
		} = surface.with_pending_state(|state| state.positioner);
		Some(Popup {
			id,
			parent,
			grab,
			size: wire_size(rect_size),
			anchor_rect: WireRect {
				x: anchor_rect.loc.x,
				y: anchor_rect.loc.y,
				width: anchor_rect.size.w.max(0) as u32,
				height: anchor_rect.size.h.max(0) as u32,
			},
			anchor: anchor_edges as u32 as u8,
			gravity: gravity as u32 as u8,
			adjustment: constraint_adjustment.bits() as u8,
			offset_x: offset.x,
			offset_y: offset.y,
		})
	}

	fn describe_toplevel(&self, id: u32, toplevel: &ToplevelSurface) -> Toplevel {
		let parent = toplevel.parent().and_then(|parent| self.id(&parent));
		with_states(toplevel.wl_surface(), |states| {
			let (title, app_id) = states
				.data_map
				.get::<XdgToplevelSurfaceData>()
				.map(|data| {
					let data = data.lock().expect("not poisoned");
					(data.title.clone(), data.app_id.clone())
				})
				.unwrap_or_default();
			let mut cached = states.cached_state.get::<SurfaceCachedState>();
			let limits = cached.current();
			Toplevel {
				id,
				parent,
				title: title.unwrap_or_default(),
				app_id: app_id.unwrap_or_default(),
				min: wire_size(limits.min_size),
				max: wire_size(limits.max_size),
			}
		})
	}

	pub fn describe(&mut self, toplevel: &ToplevelSurface) {
		let Some(view) = self.view(toplevel.wl_surface()) else {
			return;
		};
		let id = view.id;
		if self.link.is_none() {
			return;
		}
		let described = self.describe_toplevel(id, toplevel);
		let Some(view) = self.view(toplevel.wl_surface()) else {
			return;
		};
		if view.described.as_ref() == Some(&described) {
			return;
		}
		view.described = Some(described.clone());
		view.announced = true;
		let wishes = std::mem::take(&mut view.wishes);
		self.event(Event::Toplevel(described));
		for wish in wishes {
			self.event(Event::Wish(WishFor { id, wish }));
		}
	}
}

fn wire_size(size: Size<i32, Logical>) -> WireSize {
	WireSize {
		width: size.w.max(0) as u32,
		height: size.h.max(0) as u32,
	}
}

fn whole_scale(scale: f64) -> i32 {
	scale.ceil().max(1.0) as i32
}

pub fn prefer_scale(surface: &WlSurface, scale: f64) {
	with_surface_tree_downward(
		surface,
		(),
		|_, _, ()| TraversalAction::DoChildren(()),
		|surface, states, ()| {
			send_surface_state(surface, states, whole_scale(scale), Transform::Normal);
			with_fractional_scale(states, |fractional| fractional.set_preferred_scale(scale));
		},
		|_, _, ()| true,
	);
}

impl State {
	pub fn link_event(&mut self, id: LinkId, event: FromLink) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		match event {
			FromLink::Joined(link) => {
				self.link_lost();
				let cursor = self.cursor.clone();
				if let Some(windows) = &mut self.windows {
					windows.link = Some((id, link));
					windows.cursor(&cursor);
				}
				self.announce_all();
			}
			FromLink::Left if windows.link.as_ref().is_some_and(|(link, _)| *link == id) => {
				self.link_lost();
			}
			FromLink::Command(command)
				if windows.link.as_ref().is_some_and(|(link, _)| *link == id) =>
			{
				self.command(command);
			}
			FromLink::Left | FromLink::Command(_) => {}
		}
		self.schedule();
	}

	fn link_lost(&mut self) {
		self.release_buttons();
		self.leave_keyboard();
		if current_data_device_selection_userdata(&self.seat).is_some() {
			clear_data_device_selection(&self.display, &self.seat);
		}
		if let Some(windows) = &mut self.windows {
			windows.link = None;
			windows.video = false;
			windows.transfers.cancel();
			windows.views.iter_mut().for_each(View::forget);
		}
	}

	fn announce_all(&mut self) {
		let surfaces: Vec<WlSurface> = match &self.windows {
			Some(windows) => windows.views.iter().map(|v| v.surface.clone()).collect(),
			None => return,
		};
		for surface in surfaces {
			self.window_committed(&surface);
		}
	}

	pub fn window_committed(&mut self, surface: &WlSurface) {
		let toplevel = self
			.window(surface)
			.and_then(|window| window.toplevel().cloned());
		let Some(windows) = &mut self.windows else {
			return;
		};
		if let Some(toplevel) = toplevel {
			windows.describe(&toplevel);
			if !toplevel.is_initial_configure_sent() {
				return;
			}
		} else if !windows.popup_committed(surface) {
			return;
		}
		if let Some(view) = windows.view(surface) {
			view.dirty = true;
			view.motion.committed(Instant::now());
		}
	}

	pub fn draw_windows(&mut self) {
		let Some(mut windows) = self.windows.take() else {
			return;
		};
		let mut views = std::mem::take(&mut windows.views);
		let time = self.time();
		let watched = windows.watched();
		let mut videos = views.iter().filter(|v| v.motion.is_video()).count();
		for view in &mut views {
			view.motion.settle(Instant::now());
			if watched && !view.ready() {
				continue;
			}
			if view.ready() {
				let had_video = view.motion.is_video();
				let video = windows.video && (had_video || videos < MAX_VIDEOS);
				if std::mem::take(&mut view.dirty) {
					self.draw_view(&windows, view, video);
				} else {
					Self::sharpen(&windows, view);
				}
				if !had_video && view.motion.is_video() {
					videos += 1;
				}
			}
			send_frames(&view.surface, &self.output, time);
		}
		windows.views = views;
		self.windows = Some(windows);
	}

	fn sharpen(windows: &Windows, view: &mut View) {
		let (Some(drawn), Some(band)) = (&view.drawn, view.motion.sharpen()) else {
			return;
		};
		let plan = Plan {
			video: None,
			exact: vec![band],
		};
		windows.draw(view.id, drawn, plan, &mut view.motion);
	}

	fn draw_view(&mut self, windows: &Windows, view: &mut View, video: bool) {
		let mapped = with_renderer_surface_state(&view.surface, |s| s.buffer().is_some());
		if mapped != Some(true) {
			if view.drawn.is_some() {
				windows.event(Event::Closed(view.id));
				view.forget();
				view.dirty = false;
			}
			return;
		}
		let geometry = match &view.popup {
			Some(popup) => PopupKind::Xdg(popup.surface.clone()).geometry(),
			None => match self.window(&view.surface) {
				Some(window) => window.geometry(),
				None => return,
			},
		};
		let pixels: Size<i32, Physical> = geometry
			.size
			.to_f64()
			.to_physical(windows.scale)
			.to_i32_round();
		if !(1..=MAX_SIDE).contains(&pixels.w) || !(1..=MAX_SIDE).contains(&pixels.h) {
			return;
		}
		if view
			.drawn
			.as_ref()
			.is_none_or(|drawn| drawn.pixels != pixels)
		{
			let framebuffer = match self
				.renderer
				.create_buffer(Fourcc::Argb8888, (pixels.w, pixels.h).into())
			{
				Ok(framebuffer) => framebuffer,
				Err(e) => {
					error!("allocating a window failed: {e}");
					return;
				}
			};
			view.motion.resized();
			view.drawn = Some(Drawn {
				framebuffer,
				damage: OutputDamageTracker::new(pixels, windows.scale, Transform::Normal),
				pixels,
				size: wire_size(geometry.size),
				fresh: true,
			});
		}
		let Some(drawn) = &mut view.drawn else {
			return;
		};
		let at: Point<i32, Physical> = geometry
			.loc
			.to_f64()
			.to_physical(windows.scale)
			.to_i32_round();
		let elements: Vec<WaylandSurfaceRenderElement<CpuRenderer>> =
			render_elements_from_surface_tree(
				&mut self.renderer,
				&view.surface,
				(-at.x, -at.y),
				windows.scale,
				1.0,
				Kind::Unspecified,
			);
		let mut target = match self.renderer.bind(&mut drawn.framebuffer) {
			Ok(target) => target,
			Err(e) => {
				error!("binding a window failed: {e}");
				return;
			}
		};
		let age = usize::from(!drawn.fresh);
		let changed: Vec<Rectangle<i32, Physical>> = match drawn.damage.render_output(
			&mut self.renderer,
			&mut target,
			age,
			&elements,
			[0.0; 4],
		) {
			Ok(result) => result.damage.cloned().unwrap_or_default(),
			Err(e) => {
				error!("drawing a window failed: {e}");
				return;
			}
		};
		drop(target);

		let limit = (pixels.w as u16, pixels.h as u16);
		let mut rects: Vec<Rect> = changed
			.iter()
			.filter_map(|r| Rect::clipped((r.loc.x, r.loc.y), (r.size.w, r.size.h), limit))
			.collect();
		if drawn.fresh {
			rects = vec![Rect::all(limit)];
			drawn.fresh = false;
		}
		drawn.size = wire_size(geometry.size);
		let mut plan = view.motion.drew(Instant::now(), rects, limit, video);
		if plan == Plan::default() {
			return;
		}
		plan.exact.extend(view.motion.sharpen());
		windows.draw(view.id, drawn, plan, &mut view.motion);
	}

	fn command(&mut self, command: Command) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		match command {
			Command::Hello(_) => {}
			Command::FrameShown(id) => {
				if let Some(view) = windows.views.iter_mut().find(|v| v.id == id) {
					view.motion.shown(Instant::now());
				}
			}
			Command::Codecs(codecs) => {
				windows.video = codecs.iter().any(|codec| codec == CODEC);
				if !windows.video {
					for view in &mut windows.views {
						view.motion.end_video();
					}
				}
			}
			Command::Configure(configure) => self.configure(&configure),
			Command::Close(id) => {
				if let Some(toplevel) = self.toplevel(id) {
					toplevel.send_close();
				}
			}
			Command::PopupPlaced(placed) => {
				let view = windows.views.iter_mut().find(|v| v.id == placed.id);
				if let Some(popup) = view.and_then(|v| v.popup.as_mut()) {
					popup.surface.with_pending_state(|state| {
						state.geometry = Rectangle::new(
							(placed.rect.x, placed.rect.y).into(),
							(
								placed.rect.width.min(MAX_SIDE as u32) as i32,
								placed.rect.height.min(MAX_SIDE as u32) as i32,
							)
								.into(),
						);
					});
					if let Some(token) = popup.repositioned.take() {
						popup.surface.send_repositioned(token);
					} else if let Err(e) = popup.surface.send_configure() {
						debug!("configuring a popup failed: {e}");
					}
				}
			}
			Command::PopupDismissed(id) => {
				let popup = windows.by_id(id).and_then(|v| v.popup.as_ref());
				if let Some(popup) = popup {
					let kind = PopupKind::Xdg(popup.surface.clone());
					if let Ok(root) = find_popup_root_surface(&kind) {
						let _ = PopupManager::dismiss_popup(&root, &kind);
					}
				}
			}
			Command::Pointer(at) => {
				let at_view = (f64::from(at.x) / FIXED_UNIT, f64::from(at.y) / FIXED_UNIT);
				self.point(at.id, at_view.into());
			}
			Command::PointerLeft => {
				self.release_buttons();
				self.move_pointer(None, (0.0, 0.0).into());
			}
			Command::Button(button) => self.button(button.button, button.down),
			Command::Scroll(scroll) => {
				let axis = if scroll.horizontal {
					Axis::Horizontal
				} else {
					Axis::Vertical
				};
				let mut frame = AxisFrame::new(self.time())
					.source(AxisSource::Wheel)
					.value(axis, f64::from(scroll.distance) / FIXED_UNIT);
				if scroll.steps != 0 {
					frame = frame.v120(axis, scroll.steps);
				}
				if let Some(pointer) = self.seat.get_pointer() {
					pointer.axis(self, frame);
					pointer.frame(self);
				}
			}
			Command::Focus(id) => {
				let surface = windows.by_id(id).map(|v| v.surface.clone());
				if let Some(keyboard) = self.seat.get_keyboard() {
					keyboard.set_focus(self, surface, SERIAL_COUNTER.next_serial());
				}
			}
			Command::Unfocus => self.leave_keyboard(),
			Command::Key(key) => {
				let changed = if key.down {
					windows.keys.insert(key.key)
				} else {
					windows.keys.remove(&key.key)
				};
				if changed {
					self.key(key.key, key.down);
				}
			}
			Command::Locks(locks) => {
				let Some(keyboard) = self.seat.get_keyboard() else {
					return;
				};
				keyboard.with_xkb_state(self, |mut xkb| {
					xkb.set_layout(Layout(locks.layout));
				});
				let mut modifiers = keyboard.modifier_state();
				let caps_lock = locks.modifiers & LOCK != 0;
				let num_lock = locks.modifiers & NUM_LOCK != 0;
				if (modifiers.caps_lock, modifiers.num_lock) != (caps_lock, num_lock) {
					modifiers.caps_lock = caps_lock;
					modifiers.num_lock = num_lock;
					keyboard.set_modifier_state(modifiers);
				}
			}
			Command::Clipboard(types) => {
				let types = sane_types(types);
				if types.is_empty() {
					clear_data_device_selection(&self.display, &self.seat);
				} else {
					set_data_device_selection(&self.display, &self.seat, types, ());
				}
			}
			Command::ClipboardWanted(request) => self.copy(request),
			Command::ClipboardContent(content) => {
				windows.transfers.received(content.transfer, content.chunk);
			}
			Command::Scale(scale) => self.rescale(f64::from(scale) / SCALE_UNIT),
			Command::Keymap(keymap) => {
				if let Some(keyboard) = self.seat.get_keyboard()
					&& let Err(e) = keyboard.set_keymap_from_string(self, keymap)
				{
					warn!("the viewer's keymap was refused: {e}");
				}
			}
		}
	}

	fn copy(&self, request: ClipboardRequest) {
		let Some((_, link)) = self.windows.as_ref().and_then(|w| w.link.as_ref()) else {
			return;
		};
		let link = link.clone();
		let transfer = request.transfer;
		let send = move |chunk| {
			let content = ClipboardContent { transfer, chunk };
			link.send(ToLink::Event(Event::ClipboardContent(content)))
				.is_ok()
		};
		match pipe2(OFlag::O_CLOEXEC) {
			Ok((content, application)) => {
				if let Err(e) =
					request_data_device_client_selection(&self.seat, request.mime_type, application)
				{
					debug!("no application has this clipboard: {e}");
				}
				send_content(content, send);
			}
			Err(e) => error!("creating a pipe failed: {e}"),
		}
	}

	fn toplevel(&self, id: u32) -> Option<ToplevelSurface> {
		let surface = self.windows.as_ref()?.by_id(id)?.surface.clone();
		self.window(&surface)?.toplevel().cloned()
	}

	fn configure(&self, configure: &Configure) {
		let Some(toplevel) = self.toplevel(configure.id) else {
			return;
		};
		let size = |side: u32| side.min(MAX_SIDE as u32) as i32;
		toplevel.with_pending_state(|state| {
			let known = configure.size.width != 0 && configure.size.height != 0;
			state.size = known.then(|| {
				let WireSize { width, height } = configure.size;
				(size(width), size(height)).into()
			});
			for (on, name) in [
				(configure.activated, Xdg::Activated),
				(configure.maximized, Xdg::Maximized),
				(configure.fullscreen, Xdg::Fullscreen),
				(configure.resizing, Xdg::Resizing),
			] {
				if on {
					state.states.set(name);
				} else {
					state.states.unset(name);
				}
			}
		});
		if toplevel.is_initial_configure_sent() {
			toplevel.send_pending_configure();
		} else {
			toplevel.send_configure();
		}
	}

	fn rescale(&mut self, scale: f64) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		if !(0.5..=8.0).contains(&scale) || windows.scale == scale {
			return;
		}
		windows.scale = scale;
		for view in &mut windows.views {
			view.drawn = None;
			view.dirty = true;
			prefer_scale(&view.surface, scale);
		}
		self.output
			.change_current_state(None, None, Some(OutputScale::Fractional(scale)), None);
	}

	fn point(&mut self, id: u32, at: Point<f64, Logical>) {
		let Some(view) = self.windows.as_ref().and_then(|w| w.by_id(id)) else {
			return;
		};
		let surface = view.surface.clone();
		let origin = match &view.popup {
			Some(popup) => PopupKind::Xdg(popup.surface.clone()).geometry().loc,
			None => match self.window(&surface) {
				Some(window) => window.geometry().loc,
				None => return,
			},
		};
		let at = at + origin.to_f64();
		let under = under_from_surface_tree(&surface, at, (0, 0), WindowSurfaceType::ALL)
			.map(|(surface, offset)| (surface, offset.to_f64()));
		self.move_pointer(under, at);
	}

	fn move_pointer(
		&mut self,
		under: Option<(WlSurface, Point<f64, Logical>)>,
		location: Point<f64, Logical>,
	) {
		let Some(pointer) = self.seat.get_pointer() else {
			return;
		};
		let event = MotionEvent {
			location,
			serial: SERIAL_COUNTER.next_serial(),
			time: self.time(),
		};
		pointer.motion(self, under, &event);
		pointer.frame(self);
	}

	fn button(&mut self, button: u32, down: bool) {
		let (Some(pointer), Some(windows)) = (self.seat.get_pointer(), &mut self.windows) else {
			return;
		};
		let changed = if down {
			windows.buttons.insert(button)
		} else {
			windows.buttons.remove(&button)
		};
		if !changed {
			return;
		}
		let event = ButtonEvent {
			button,
			state: if down {
				ButtonState::Pressed
			} else {
				ButtonState::Released
			},
			serial: SERIAL_COUNTER.next_serial(),
			time: self.time(),
		};
		pointer.button(self, &event);
		pointer.frame(self);
	}

	fn release_buttons(&mut self) {
		let held = self.windows.as_ref().map(|w| w.buttons.clone());
		for button in held.into_iter().flatten() {
			self.button(button, false);
		}
	}

	fn leave_keyboard(&mut self) {
		let held = self.windows.as_mut().map(|w| std::mem::take(&mut w.keys));
		for key in held.into_iter().flatten() {
			self.key(key, false);
		}
		if let Some(keyboard) = self.seat.get_keyboard() {
			keyboard.set_focus(self, None, SERIAL_COUNTER.next_serial());
		}
	}
}

impl Windows {
	fn popup_committed(&mut self, surface: &WlSurface) -> bool {
		let watched = self.watched();
		let Some(view) = self.view(surface) else {
			return false;
		};
		let Some(popup) = &view.popup else {
			return false;
		};
		let (id, grab, popup) = (view.id, popup.grab, popup.surface.clone());
		if view.announced {
			return popup.is_initial_configure_sent();
		}
		if watched {
			if let Some(description) = self.describe_popup(id, &popup, grab) {
				if let Some(view) = self.view(surface) {
					view.announced = true;
				}
				self.event(Event::Popup(description));
			}
		} else if !popup.is_initial_configure_sent()
			&& let Err(e) = popup.send_configure()
		{
			debug!("configuring a popup failed: {e}");
		}
		popup.is_initial_configure_sent()
	}
}

fn send_frames(surface: &WlSurface, output: &Output, time: u32) {
	let time = Duration::from_millis(time.into());
	send_frames_surface_tree(surface, output, time, Some(Duration::ZERO), |_, _| {
		Some(output.clone())
	});
}
