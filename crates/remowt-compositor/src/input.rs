use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState, Keycode};
use smithay::desktop::WindowSurfaceType;
use smithay::input::keyboard::{FilterResult, Keysym};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};

use crate::rfb::{FromViewer, Rect, ViewerId};
use crate::state::{State, Viewer};

const BUTTONS: [(u8, u32); 3] = [(1 << 0, 0x110), (1 << 1, 0x112), (1 << 2, 0x111)];
const WHEEL: [(u8, Axis, i32); 4] = [
	(1 << 3, Axis::Vertical, -120),
	(1 << 4, Axis::Vertical, 120),
	(1 << 5, Axis::Horizontal, -120),
	(1 << 6, Axis::Horizontal, 120),
];
const WHEEL_STEP: f64 = 15.0 / 120.0;
const XKB_OFFSET: u32 = 8;

impl State {
	pub fn viewer_event(&mut self, id: ViewerId, event: FromViewer) {
		match event {
			FromViewer::Joined(to) => {
				self.viewers.insert(
					id,
					Viewer {
						to,
						wants_frame: false,
						damage: vec![Rect::all(self.size)],
						cursor_changed: true,
					},
				);
			}
			FromViewer::Left { held_keys, buttons } => {
				self.viewers.remove(&id);
				for key in held_keys {
					self.key(key, false);
				}
				self.buttons(buttons, 0);
			}
			FromViewer::WantsFrame { whole } => {
				let size = self.size;
				let Some(viewer) = self.viewers.get_mut(&id) else {
					return;
				};
				viewer.wants_frame = true;
				if whole {
					viewer.damage = vec![Rect::all(size)];
				}
				self.send_updates();
				if self.pending_frame() {
					self.schedule();
				}
			}
			FromViewer::Key { key, down } => self.key(key, down),
			FromViewer::Pointer {
				x,
				y,
				before,
				buttons,
			} => {
				self.motion((f64::from(x), f64::from(y)).into());
				self.buttons(before, buttons);
			}
		}
	}

	pub fn key(&mut self, key: u32, down: bool) {
		let Some(keyboard) = self.seat.get_keyboard() else {
			return;
		};
		let state = if down {
			KeyState::Pressed
		} else {
			KeyState::Released
		};
		let time = self.time();
		let one_screen = self.windows.is_none();
		let switch = keyboard.input::<(), _>(
			self,
			Keycode::new(key + XKB_OFFSET),
			state,
			SERIAL_COUNTER.next_serial(),
			time,
			|_, modifiers, key| {
				if one_screen && modifiers.alt && key.modified_sym() == Keysym::Escape {
					FilterResult::Intercept(())
				} else {
					FilterResult::Forward
				}
			},
		);
		if switch.is_some() && down {
			let lowest = self.space.elements().next().cloned();
			self.activate(lowest.as_ref());
		}
	}

	fn under(&self, at: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
		self.space.element_under(at).and_then(|(window, location)| {
			window
				.surface_under(at - location.to_f64(), WindowSurfaceType::ALL)
				.map(|(surface, offset)| (surface, (offset + location).to_f64()))
		})
	}

	fn motion(&mut self, location: Point<f64, Logical>) {
		let Some(pointer) = self.seat.get_pointer() else {
			return;
		};
		let event = MotionEvent {
			location,
			serial: SERIAL_COUNTER.next_serial(),
			time: self.time(),
		};
		let under = self.under(location);
		pointer.motion(self, under, &event);
		pointer.frame(self);
	}

	fn buttons(&mut self, before: u8, now: u8) {
		let Some(pointer) = self.seat.get_pointer() else {
			return;
		};
		let changed = before ^ now;
		for (bit, button) in BUTTONS {
			if changed & bit == 0 {
				continue;
			}
			let down = now & bit != 0;
			if down && !pointer.is_grabbed() {
				let window = self
					.space
					.element_under(pointer.current_location())
					.map(|(window, _)| window.clone());
				if window.is_some() {
					self.activate(window.as_ref());
				}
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
		for (bit, axis, step) in WHEEL {
			if changed & bit == 0 || now & bit == 0 {
				continue;
			}
			let frame = AxisFrame::new(self.time())
				.source(AxisSource::Wheel)
				.value(axis, f64::from(step) * WHEEL_STEP)
				.v120(axis, step);
			pointer.axis(self, frame);
			pointer.frame(self);
		}
	}
}
