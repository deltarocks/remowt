use remowt_link_shared::window::{Event, PointerMode, PointerModeOf};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::input::pointer::{MotionEvent, PointerHandle, RelativeMotionEvent};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};
use smithay::wayland::compositor::get_parent;
use smithay::wayland::pointer_constraints::{
	PointerConstraint, PointerConstraintsHandler, with_pointer_constraint,
};

use crate::state::State;

impl PointerConstraintsHandler for State {
	fn new_constraint(&mut self, _: &WlSurface, _: &PointerHandle<Self>) {}

	fn cursor_position_hint(
		&mut self,
		_: &WlSurface,
		_: &PointerHandle<Self>,
		_: Point<f64, Logical>,
	) {
	}
}

fn root(surface: &WlSurface) -> WlSurface {
	let mut root = surface.clone();
	while let Some(parent) = get_parent(&root) {
		root = parent;
	}
	root
}

impl State {
	fn constraint(&self) -> Option<(WlSurface, PointerMode, bool)> {
		let pointer = self.seat.get_pointer()?;
		let surface = pointer.current_focus()?;
		let found = with_pointer_constraint(&surface, &pointer, |constraint| {
			let constraint = constraint?;
			let mode = match &*constraint {
				PointerConstraint::Confined(_) => PointerMode::Confined,
				PointerConstraint::Locked(_) => PointerMode::Locked,
			};
			let at = (pointer.current_location() - self.pointer_origin).to_i32_floor();
			let active = constraint.is_active();
			let inside = constraint.region().is_none_or(|region| region.contains(at));
			(active || inside).then_some((mode, active))
		});
		found.map(|(mode, active)| (surface, mode, active))
	}

	pub fn pointer_is_locked(&self) -> bool {
		matches!(self.constraint(), Some((_, PointerMode::Locked, true)))
	}

	pub fn pointer_is_confined(&self) -> bool {
		matches!(self.constraint(), Some((_, PointerMode::Confined, true)))
	}

	pub fn update_constraint(&mut self) {
		let found = self.constraint();
		let allowed = if self.windows.is_some() {
			self.tell_pointer_mode(found.as_ref())
		} else {
			let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
			let focused = |surface: &WlSurface| focus.map(|f| root(&f)) == Some(root(surface));
			found.as_ref().is_some_and(|(surface, ..)| focused(surface))
		};
		if let (Some((surface, _, active)), Some(pointer)) = (&found, self.seat.get_pointer())
			&& *active != allowed
		{
			with_pointer_constraint(surface, &pointer, |constraint| match constraint {
				Some(constraint) if allowed => constraint.activate(),
				Some(constraint) => constraint.deactivate(),
				None => {}
			});
		}
		if self.windows.is_none() {
			self.set_relative(self.pointer_is_locked());
		}
	}

	fn tell_pointer_mode(&mut self, found: Option<&(WlSurface, PointerMode, bool)>) -> bool {
		let Some(windows) = &mut self.windows else {
			return false;
		};
		let wanted = found.and_then(|(surface, mode, _)| {
			let id = windows.pointing?;
			let window = windows.toplevel_of(surface)?;
			let focus = windows.view(windows.link(id)?.focus?)?;
			let focused = windows.toplevel_of(&focus.surface)?.id == window.id;
			focused.then(|| (id, window.id, mode.clone()))
		});
		if windows.pointer_mode != wanted {
			let before = std::mem::replace(&mut windows.pointer_mode, wanted.clone());
			if let Some((id, window, _)) = before {
				let stays = wanted.as_ref().is_some_and(|(link, ..)| *link == id);
				if let Some(link) = windows.link_mut(id) {
					link.captured = false;
					if !stays {
						link.event(Event::PointerMode(PointerModeOf {
							id: window,
							mode: PointerMode::Free,
						}));
					}
				}
			}
			if let Some((id, window, mode)) = &wanted
				&& let Some(link) = windows.link(*id)
			{
				link.event(Event::PointerMode(PointerModeOf {
					id: *window,
					mode: mode.clone(),
				}));
			}
		}
		match wanted {
			Some((id, _, PointerMode::Locked)) => windows.link(id).is_some_and(|l| l.captured),
			wanted => wanted.is_some(),
		}
	}

	fn confined(&self, to: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
		let Some((surface, PointerMode::Confined, true)) = self.constraint() else {
			return None;
		};
		let pointer = self.seat.get_pointer()?;
		let size = with_renderer_surface_state(&surface, |state| state.surface_size())??;
		let at = to - self.pointer_origin;
		let at: Point<f64, Logical> = (
			at.x.clamp(0.0, f64::from(size.w - 1).max(0.0)),
			at.y.clamp(0.0, f64::from(size.h - 1).max(0.0)),
		)
			.into();
		let inside = with_pointer_constraint(&surface, &pointer, |constraint| {
			constraint.is_none_or(|constraint| {
				let region = constraint.region();
				region.is_none_or(|region| region.contains(at.to_i32_floor()))
			})
		});
		let to = if inside {
			at + self.pointer_origin
		} else {
			pointer.current_location()
		};
		Some((surface, to))
	}

	pub fn move_pointer(
		&mut self,
		under: Option<(WlSurface, Point<f64, Logical>)>,
		location: Point<f64, Logical>,
	) {
		let Some(pointer) = self.seat.get_pointer() else {
			return;
		};
		let (under, location) = match self.confined(location) {
			Some((surface, location)) => (Some((surface, self.pointer_origin)), location),
			None => (under, location),
		};
		let focus = pointer.current_focus();
		let stays = focus.is_some() && focus == under.as_ref().map(|(surface, _)| surface.clone());
		let delta = location - pointer.current_location();
		if stays && delta != (0.0, 0.0).into() {
			self.send_relative(&pointer, delta);
		}
		let event = MotionEvent {
			location,
			serial: SERIAL_COUNTER.next_serial(),
			time: self.time(),
		};
		pointer.motion(self, under.clone(), &event);
		pointer.frame(self);
		if let Some((surface, origin)) = under
			&& pointer.current_focus().as_ref() == Some(&surface)
		{
			self.pointer_origin = origin;
		}
	}

	pub fn move_relative(&mut self, delta: Point<f64, Logical>) {
		if let Some(pointer) = self.seat.get_pointer()
			&& delta != (0.0, 0.0).into()
		{
			self.send_relative(&pointer, delta);
			pointer.frame(self);
		}
	}

	fn send_relative(&mut self, pointer: &PointerHandle<Self>, delta: Point<f64, Logical>) {
		let focus = pointer.current_focus().map(|f| (f, self.pointer_origin));
		let event = RelativeMotionEvent {
			delta,
			delta_unaccel: delta,
			utime: self.started.elapsed().as_micros() as u64,
		};
		pointer.relative_motion(self, focus, &event);
	}
}
