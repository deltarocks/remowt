use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::{
	wl_buffer::{self, WlBuffer},
	wl_callback::{self, WlCallback},
	wl_compositor::WlCompositor,
	wl_data_device::{self, WlDataDevice},
	wl_data_device_manager::WlDataDeviceManager,
	wl_data_offer::{self, WlDataOffer},
	wl_keyboard::{self, KeyState, KeymapFormat, WlKeyboard},
	wl_pointer::{self, Axis, ButtonState, WlPointer},
	wl_registry::WlRegistry,
	wl_seat::{self, Capability, WlSeat},
	wl_shm::WlShm,
	wl_shm_pool::WlShmPool,
	wl_subcompositor::WlSubcompositor,
	wl_subsurface::WlSubsurface,
	wl_surface::{self, WlSurface},
};
use wayland_client::{
	Connection, Dispatch, Proxy as _, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
	wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
	wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
	wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
	wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
	wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::shell::client::{
	xdg_surface::{self, XdgSurface},
	xdg_toplevel::{self, XdgToplevel},
	xdg_wm_base::{self, XdgWmBase},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
	zwlr_layer_shell_v1::ZwlrLayerShellV1,
	zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

use super::{Offer, State};
use crate::paint::Size;
use crate::{Flow, Input, Span};

const BTN_LEFT: u32 = 0x110;

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: WlDataDeviceManager);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: WpFractionalScaleManagerV1);
delegate_noop!(State: WpCursorShapeManagerV1);
delegate_noop!(State: WpCursorShapeDeviceV1);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: ignore WlShm);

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

impl Dispatch<WlCallback, Span> for State {
	fn event(
		state: &mut Self,
		_: &WlCallback,
		event: wl_callback::Event,
		span: &Span,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_callback::Event::Done { .. } = event {
			state.redraw |= state.app.presented(*span) == Flow::Redraw;
			state.redraw |= state.app.animating();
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

impl Dispatch<WlSurface, ()> for State {
	fn event(
		state: &mut Self,
		surface: &WlSurface,
		event: wl_surface::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_surface::Event::PreferredBufferScale { factor } = event
			&& *surface == state.backdrop
			&& !state.fractional
		{
			state.rescaled(factor as f32);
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
			state.rescaled(scale as f32 / 120.0);
		}
	}
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
	fn event(
		state: &mut Self,
		layer: &ZwlrLayerSurfaceV1,
		event: zwlr_layer_surface_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			zwlr_layer_surface_v1::Event::Configure {
				serial,
				width,
				height,
			} => {
				layer.ack_configure(serial);
				state.configured(Size {
					width: width as f32,
					height: height as f32,
				});
			}
			zwlr_layer_surface_v1::Event::Closed => state.closed = true,
			_ => {}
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

impl Dispatch<XdgSurface, ()> for State {
	fn event(
		state: &mut Self,
		surface: &XdgSurface,
		event: xdg_surface::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_surface::Event::Configure { serial } = event {
			surface.ack_configure(serial);
			state.configured(state.bounds);
		}
	}
}

impl Dispatch<XdgToplevel, ()> for State {
	fn event(
		state: &mut Self,
		_: &XdgToplevel,
		event: xdg_toplevel::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			xdg_toplevel::Event::Close => state.input(Input::Escape),
			xdg_toplevel::Event::Configure { width, height, .. }
			| xdg_toplevel::Event::ConfigureBounds { width, height } => {
				state.bounded(width, height);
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
		if capabilities.contains(Capability::Keyboard) && !state.has_keyboard {
			seat.get_keyboard(qh, ());
			state.has_keyboard = true;
		}
		if capabilities.contains(Capability::Pointer) && !state.has_pointer {
			seat.get_pointer(qh, ());
			state.has_pointer = true;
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
			} => state.keyboard.keymap(fd, size),
			wl_keyboard::Event::Enter { .. } => state.input(Input::Focused(true)),
			wl_keyboard::Event::Leave { .. } => {
				state.keyboard.leave();
				state.input(Input::Focused(false));
			}
			wl_keyboard::Event::Key {
				key,
				state: WEnum::Value(KeyState::Pressed),
				..
			} => {
				for pressed in state.keyboard.press(key) {
					state.pressed(pressed);
				}
			}
			wl_keyboard::Event::Key { key, .. } => state.keyboard.release(key),
			wl_keyboard::Event::Modifiers {
				mods_depressed,
				mods_latched,
				mods_locked,
				group,
				..
			} => state
				.keyboard
				.modifiers(mods_depressed, mods_latched, mods_locked, group),
			wl_keyboard::Event::RepeatInfo { rate, delay } => {
				state.keyboard.repeat_info(rate, delay);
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
		qh: &QueueHandle<Self>,
	) {
		match event {
			wl_pointer::Event::Enter {
				serial,
				surface,
				surface_x,
				surface_y,
			} => {
				if let Some(shapes) = &state.cursor_shapes {
					let device = shapes.get_pointer(pointer, qh, ());
					device.set_shape(serial, Shape::Default);
					device.destroy();
				}
				if surface == state.dialog {
					state.moved(surface_x as f32, surface_y as f32);
				}
			}
			wl_pointer::Event::Leave { .. } => state.pointer = None,
			wl_pointer::Event::Motion {
				surface_x,
				surface_y,
				..
			} if state.pointer.is_some() => state.moved(surface_x as f32, surface_y as f32),
			wl_pointer::Event::Button {
				button: BTN_LEFT,
				state: WEnum::Value(ButtonState::Pressed),
				..
			} => {
				if let Some((x, y)) = state.pointer {
					state.input(Input::Clicked { x, y });
				}
			}
			wl_pointer::Event::Axis {
				axis: WEnum::Value(Axis::VerticalScroll),
				value,
				..
			} => state.input(Input::Scrolled(value as f32)),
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
				if let Some(old) = std::mem::replace(&mut state.selection, selected) {
					old.offer.destroy();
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
