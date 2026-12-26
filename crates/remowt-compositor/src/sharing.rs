use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::unistd::pipe2;
use remowt_link_shared::clipboard::{sane_types, send_content};
use remowt_link_shared::window::{
	ClipboardContent, ClipboardRequest, Command, Event, FIXED_UNIT, Key, Locks, Motion, Placed,
	PointerMode, Role, SCALE_UNIT, Scroll,
};
use remowt_video::CODEC;
use smithay::backend::input::{Axis, AxisSource, ButtonState};
use smithay::desktop::utils::under_from_surface_tree;
use smithay::desktop::{PopupKind, PopupManager, WindowSurfaceType, find_popup_root_surface};
use smithay::input::keyboard::Layout;
use smithay::input::pointer::{AxisFrame, ButtonEvent};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};
use smithay::wayland::selection::data_device::{
	clear_data_device_selection, current_data_device_selection_userdata,
	request_data_device_client_selection, set_data_device_selection,
};
use tracing::{debug, error, warn};

use crate::link::{FromLink, LinkId, ToLink};
use crate::state::State;
use crate::windows::{MAX_SIDE, Windows};

const LOCK: u32 = 1 << 1;
const NUM_LOCK: u32 = 1 << 4;
const REST: Duration = Duration::from_secs(1);

fn sane_scale(scale: u32) -> Option<f64> {
	Some(f64::from(scale) / SCALE_UNIT).filter(|scale| (0.5..=8.0).contains(scale))
}

impl Windows {
	fn may_use(&self, id: LinkId) -> bool {
		self.link(id).is_some_and(|link| link.role != Role::Watch)
	}

	fn manages(&self, id: LinkId, window: u32) -> bool {
		match self.leader(window) {
			Some(leader) => leader == id,
			None => self.pointing == Some(id),
		}
	}

	pub fn offer(&self, types: Vec<String>) {
		if let Some(link) = self.typing.or(self.pointing).and_then(|id| self.link(id)) {
			link.event(Event::Clipboard(types));
		}
	}

	pub fn paste(&mut self, from: LinkId, mime_type: String, application: OwnedFd) {
		let Some(link) = self.link_mut(from) else {
			return;
		};
		if let Some(transfer) = link.transfers.start(application) {
			link.event(Event::ClipboardWanted(ClipboardRequest {
				transfer,
				mime_type,
			}));
		}
	}
}

impl State {
	pub fn link_event(&mut self, id: LinkId, event: FromLink) {
		match event {
			FromLink::Joined(joined) => self.link_joined(id, joined),
			FromLink::Left => self.link_left(id),
			FromLink::Command(command) => self.command(id, command),
		}
		self.schedule();
	}

	fn command(&mut self, from: LinkId, command: Command) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		let may_use = windows.may_use(from);
		let Some(link) = windows.link_mut(from) else {
			return;
		};
		match command {
			Command::Hello(_) => {}
			Command::Role(role) => self.change_role(from, role),
			Command::Shows(shows) => self.show_only(from, shows),
			Command::Configure(configure) => self.configure(from, configure),
			Command::FrameShown(id) => {
				if let Some(shown) = link.shown.get_mut(&id) {
					shown.motion.shown(Instant::now());
				}
			}
			Command::Codecs(codecs) => {
				link.video = codecs.iter().any(|codec| codec == CODEC);
				if !link.video {
					for shown in link.shown.values_mut() {
						shown.motion.end_video();
					}
				}
			}
			Command::Focus(id) if !may_use => link.focus = Some(id),
			Command::Unfocus if !may_use => link.focus = None,
			Command::Locks(locks) if !may_use => link.locks = Some(locks),
			Command::Keymap(keymap) if !may_use => link.keymap = Some(keymap),
			Command::Scale(scale) if !may_use => link.scale = sane_scale(scale),
			_ if !may_use => {}
			Command::Close(id) => {
				if let Some(toplevel) = self.toplevel(id) {
					toplevel.send_close();
				}
			}
			Command::PopupPlaced(placed) => self.popup_placed(from, &placed),
			Command::PopupDismissed(id) => {
				let popup = windows
					.view(id)
					.filter(|_| windows.manages(from, id))
					.and_then(|v| v.popup.as_ref());
				if let Some(popup) = popup {
					let kind = PopupKind::Xdg(popup.surface.clone());
					if let Ok(root) = find_popup_root_surface(&kind) {
						let _ = PopupManager::dismiss_popup(&root, &kind);
					}
				}
			}
			Command::Pointer(at) => {
				let place = (f64::from(at.x) / FIXED_UNIT, f64::from(at.y) / FIXED_UNIT).into();
				link.at = Some((at.id, place));
				if self.takes_pointer(from, false) && !self.pointer_is_locked() {
					self.point(at.id, place);
				}
			}
			Command::PointerLeft => {
				link.at = None;
				if windows.pointing == Some(from) && !self.pointer_is_confined() {
					self.leave_pointer();
				}
			}
			Command::Motion(motion) => self.moved(from, &motion),
			Command::PointerLocked(locked) => {
				let wanted = matches!(
					&windows.pointer_mode,
					Some((id, _, PointerMode::Locked)) if *id == from
				);
				if let Some(link) = windows.link_mut(from) {
					link.captured = locked && wanted;
				}
			}
			Command::Button(button) => self.press(from, button.button, button.down),
			Command::Scroll(scroll) => self.scroll(from, &scroll),
			Command::Decorations(wanted) => {
				if link.role == Role::Lead {
					self.decorate(wanted.id, &wanted.mode);
				}
			}
			Command::Focus(id) => {
				link.focus = Some(id);
				if windows.typing == Some(from) {
					self.focus_window(Some(id));
				} else if windows
					.typing
					.and_then(|id| windows.link(id)?.focus)
					.is_none()
				{
					self.types(from);
				}
			}
			Command::Unfocus => {
				link.focus = None;
				if windows.typing == Some(from) {
					self.leave_keyboard();
					self.hand_keyboard();
				}
			}
			Command::Key(key) => self.type_key(from, &key),
			Command::Locks(locks) => {
				link.locks = Some(locks.clone());
				if windows.typing.is_none_or(|typing| typing == from) {
					self.lock_keys(&locks);
				}
			}
			Command::Keymap(keymap) => {
				link.keymap = Some(keymap);
				if windows.typing.is_none_or(|typing| typing == from) {
					self.load_keymap(from);
				}
			}
			Command::Clipboard(types) => {
				link.clipboard = sane_types(types);
				link.clipboard_changed = true;
				if windows.typing.is_none_or(|typing| typing == from) {
					self.select(from);
				}
			}
			Command::ClipboardWanted(request) => self.copy(from, request),
			Command::ClipboardContent(content) => {
				link.transfers.received(content.transfer, content.chunk);
			}
			Command::Scale(scale) => {
				let Some(scale) = sane_scale(scale) else {
					return;
				};
				link.scale = Some(scale);
				let led: Vec<u32> = windows
					.views
					.iter()
					.filter(|v| v.leader == Some(from))
					.map(|v| v.id)
					.collect();
				for id in led {
					self.rescale(id, scale);
				}
			}
		}
	}

	fn popup_placed(&mut self, from: LinkId, placed: &Placed) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		if windows.leader(placed.id) != Some(from) {
			return;
		}
		let view = windows.view_mut(placed.id);
		let Some(popup) = view.and_then(|v| v.popup.as_mut()) else {
			return;
		};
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
		windows.tell_place(placed.id);
	}

	fn uses(&mut self, from: LinkId, id: Option<u32>) {
		let Some(windows) = &self.windows else {
			return;
		};
		let Some(link) = windows.link(from) else {
			return;
		};
		let window = id
			.and_then(|id| windows.view(id))
			.and_then(|view| windows.toplevel_of(&view.surface))
			.filter(|window| window.leader != Some(from) && link.leads(window.id))
			.map(|window| window.id);
		if let Some(window) = window {
			self.set_leader(window, Some(from));
		}
	}

	fn takes_pointer(&mut self, from: LinkId, acts: bool) -> bool {
		let Some(windows) = &mut self.windows else {
			return false;
		};
		if windows.pointing == Some(from) {
			windows.pointed_at = Instant::now();
			return true;
		}
		let Some(link) = windows.link(from) else {
			return false;
		};
		if let Some(holder) = windows.pointing.and_then(|id| windows.link(id)) {
			let yields = acts && holder.role == Role::Assist && link.role == Role::Lead;
			let busy = holder.captured || !holder.buttons.is_empty();
			let rests = windows.pointed_at.elapsed() >= REST;
			if !yields && (busy || !acts && !rests) {
				return false;
			}
		}
		let at = link.at.filter(|_| acts);
		self.release_buttons();
		if let Some(windows) = &mut self.windows {
			if let Some(holder) = windows.pointing.and_then(|id| windows.link_mut(id)) {
				holder.captured = false;
			}
			windows.pointing = Some(from);
			windows.pointed_at = Instant::now();
		}
		self.update_constraint();
		if let Some((id, at)) = at {
			self.point(id, at);
		}
		true
	}

	fn moved(&mut self, from: LinkId, motion: &Motion) {
		if !self.takes_pointer(from, false) {
			return;
		}
		let delta: Point<f64, Logical> = (
			f64::from(motion.dx) / FIXED_UNIT,
			f64::from(motion.dy) / FIXED_UNIT,
		)
			.into();
		if self.pointer_is_locked() {
			self.move_relative(delta);
			return;
		}
		let Some((id, at)) = self.windows.as_ref().and_then(|w| w.link(from)?.at) else {
			return;
		};
		let Some(size) = self.windows.as_ref().and_then(|w| w.drawn_size(id)) else {
			return;
		};
		let at: Point<f64, Logical> = (
			(at.x + delta.x).clamp(0.0, size.w - 1.0),
			(at.y + delta.y).clamp(0.0, size.h - 1.0),
		)
			.into();
		if let Some(link) = self.windows.as_mut().and_then(|w| w.link_mut(from)) {
			link.at = Some((id, at));
		}
		self.point(id, at);
	}

	fn point(&mut self, id: u32, at: Point<f64, Logical>) {
		let Some(windows) = &self.windows else {
			return;
		};
		let Some(view) = windows.view(id) else {
			return;
		};
		if self.pointer_is_confined()
			&& let Some((_, confined, _)) = &windows.pointer_mode
			&& windows.toplevel_of(&view.surface).map(|v| v.id) != Some(*confined)
		{
			return;
		}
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

	fn press(&mut self, from: LinkId, button: u32, down: bool) {
		if down && !self.takes_pointer(from, true) {
			return;
		}
		let Some(link) = self.windows.as_mut().and_then(|w| w.link_mut(from)) else {
			return;
		};
		let changed = if down {
			link.buttons.insert(button)
		} else {
			link.buttons.remove(&button)
		};
		if !changed {
			return;
		}
		if down {
			let (at, focused) = (link.at.map(|(id, _)| id), link.focus.is_some());
			if focused {
				self.types(from);
			}
			self.uses(from, at);
		}
		self.button(button, down);
	}

	fn button(&mut self, button: u32, down: bool) {
		let Some(pointer) = self.seat.get_pointer() else {
			return;
		};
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

	fn scroll(&mut self, from: LinkId, scroll: &Scroll) {
		if !self.takes_pointer(from, true) {
			return;
		}
		let at = self.windows.as_ref().and_then(|w| w.link(from)?.at);
		self.uses(from, at.map(|(id, _)| id));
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

	fn release_buttons(&mut self) {
		let holder = self.windows.as_mut().and_then(|w| {
			let id = w.pointing?;
			w.link_mut(id)
		});
		let held = holder.map(|link| std::mem::take(&mut link.buttons));
		for button in held.into_iter().flatten() {
			self.button(button, false);
		}
	}

	fn leave_pointer(&mut self) {
		self.release_buttons();
		if let Some(windows) = &mut self.windows {
			windows.pointing = None;
		}
		self.move_pointer(None, (0.0, 0.0).into());
	}

	fn type_key(&mut self, from: LinkId, key: &Key) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		let has_keyboard = windows.typing == Some(from);
		let Some(link) = windows.link_mut(from) else {
			return;
		};
		let focus = link.focus;
		if key.down && focus.is_none() && !has_keyboard {
			return;
		}
		if key.down {
			self.types(from);
		}
		let Some(link) = self.windows.as_mut().and_then(|w| w.link_mut(from)) else {
			return;
		};
		let changed = if key.down {
			link.keys.insert(key.key)
		} else {
			link.keys.remove(&key.key)
		};
		if !changed {
			return;
		}
		if key.down {
			self.uses(from, focus);
		}
		self.key(key.key, key.down);
	}

	fn types(&mut self, from: LinkId) {
		let Some(windows) = &self.windows else {
			return;
		};
		if windows.typing == Some(from) {
			return;
		}
		self.release_keys();
		let Some(windows) = &mut self.windows else {
			return;
		};
		windows.typing = Some(from);
		let Some(link) = windows.link(from) else {
			return;
		};
		let (locks, focus) = (link.locks.clone(), link.focus);
		self.load_keymap(from);
		if let Some(locks) = locks {
			self.lock_keys(&locks);
		}
		self.select(from);
		self.focus_window(focus);
	}

	fn release_keys(&mut self) {
		let holder = self.windows.as_mut().and_then(|w| {
			let id = w.typing?;
			w.link_mut(id)
		});
		let held = holder.map(|link| std::mem::take(&mut link.keys));
		for key in held.into_iter().flatten() {
			self.key(key, false);
		}
	}

	fn focus_window(&mut self, id: Option<u32>) {
		let windows = self.windows.as_ref();
		let surface = id
			.and_then(|id| windows?.view(id))
			.map(|v| v.surface.clone());
		if let Some(keyboard) = self.seat.get_keyboard() {
			keyboard.set_focus(self, surface, SERIAL_COUNTER.next_serial());
		}
	}

	fn leave_keyboard(&mut self) {
		self.release_keys();
		self.focus_window(None);
	}

	pub fn hand_keyboard(&mut self) {
		let next = self.windows.as_ref().and_then(|windows| {
			let typist = windows.typing.and_then(|id| windows.link(id));
			if typist.is_some_and(|link| link.focus.is_some()) {
				return None;
			}
			let mut focused = windows.links.iter().rev().filter(|l| l.focus.is_some());
			focused.find(|link| link.role == Role::Lead)
		});
		if let Some(id) = next.map(|link| link.id) {
			self.types(id);
		}
	}

	fn load_keymap(&mut self, from: LinkId) {
		let Some(windows) = &mut self.windows else {
			return;
		};
		let keymap = windows.link(from).and_then(|link| link.keymap.clone());
		if windows.keymap == keymap {
			return;
		}
		windows.keymap.clone_from(&keymap);
		let keymap = keymap.unwrap_or_else(|| self.keymap.clone());
		if let Some(keyboard) = self.seat.get_keyboard()
			&& let Err(e) = keyboard.set_keymap_from_string(self, keymap)
		{
			warn!("the viewer's keymap was refused: {e}");
		}
	}

	fn lock_keys(&mut self, locks: &Locks) {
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

	fn selected(&self) -> Option<LinkId> {
		current_data_device_selection_userdata(&self.seat).map(|id| *id)
	}

	fn select(&mut self, from: LinkId) {
		let others = self.selected().is_some_and(|id| id != from);
		let Some(link) = self.windows.as_mut().and_then(|w| w.link_mut(from)) else {
			return;
		};
		if !std::mem::take(&mut link.clipboard_changed) && !others {
			return;
		}
		let types = link.clipboard.clone();
		if types.is_empty() {
			clear_data_device_selection(&self.display, &self.seat);
		} else {
			set_data_device_selection(&self.display, &self.seat, types, from);
		}
	}

	fn copy(&self, to: LinkId, request: ClipboardRequest) {
		let Some(link) = self.windows.as_ref().and_then(|w| w.link(to)) else {
			return;
		};
		let link = link.to.clone();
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

	pub fn stop_input(&mut self, id: LinkId) {
		if self.selected() == Some(id) {
			clear_data_device_selection(&self.display, &self.seat);
		}
		let Some(windows) = &mut self.windows else {
			return;
		};
		let (typing, pointing) = (windows.typing == Some(id), windows.pointing == Some(id));
		if let Some(link) = windows.link_mut(id) {
			link.transfers.cancel();
		}
		if pointing {
			self.leave_pointer();
		}
		if typing {
			self.leave_keyboard();
			if let Some(windows) = &mut self.windows {
				windows.typing = None;
			}
			self.hand_keyboard();
		}
	}
}
