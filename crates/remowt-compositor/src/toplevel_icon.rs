use std::sync::{Arc, Mutex};

use remowt_link_shared::window::Image;
use smithay::reexports::wayland_protocols::xdg::toplevel_icon::v1::server::xdg_toplevel_icon_manager_v1::{
	self, XdgToplevelIconManagerV1,
};
use smithay::reexports::wayland_protocols::xdg::toplevel_icon::v1::server::xdg_toplevel_icon_v1::{
	self, XdgToplevelIconV1,
};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_shm::Format;
use smithay::reexports::wayland_server::{
	Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource as _,
};
use smithay::wayland::shm::with_buffer_contents;
use tracing::debug;

use crate::icons::{MAX_FILE, SIZE};
use crate::state::State;

const MAX_SIDE: i32 = 256;

#[derive(Debug, PartialEq, Eq)]
pub struct Pixels {
	side: u32,
	rgba: Vec<u8>,
}

enum Unusable {
	Invalid,
	Unsupported,
}

impl Pixels {
	fn rank(&self) -> (bool, u32) {
		(self.side < SIZE, self.side.abs_diff(SIZE))
	}

	fn read(buffer: &WlBuffer) -> Result<Self, Unusable> {
		let read = with_buffer_contents(buffer, |data, len, layout| {
			let side = layout.width;
			if layout.height != side {
				return Err(Unusable::Invalid);
			}
			let opaque = match layout.format {
				Format::Argb8888 => false,
				Format::Xrgb8888 => true,
				_ => return Err(Unusable::Unsupported),
			};
			if !(1..=MAX_SIDE).contains(&side) {
				return Err(Unusable::Unsupported);
			}
			let (Ok(offset), Ok(stride)) = (
				usize::try_from(layout.offset),
				usize::try_from(layout.stride),
			) else {
				return Err(Unusable::Unsupported);
			};
			let pixels = side as usize;
			let mut rgba = Vec::with_capacity(pixels * pixels * 4);
			for y in 0..pixels {
				for x in 0..pixels {
					let at = offset + y * stride + x * 4;
					if at + 4 > len {
						return Err(Unusable::Unsupported);
					}
					// SAFETY: `at + 4` is within the `len` bytes of the pool.
					let [b, g, r, a] = unsafe { data.add(at).cast::<[u8; 4]>().read_unaligned() };
					let a = if opaque { 255 } else { a };
					let straight = |c: u8| match a {
						0 => 0,
						a => (u32::from(c) * 255 / u32::from(a)).min(255) as u8,
					};
					rgba.extend([straight(r), straight(g), straight(b), a]);
				}
			}
			Ok(Self {
				side: side as u32,
				rgba,
			})
		});
		read.map_err(|_| Unusable::Invalid)?
	}

	pub fn png(&self) -> Option<Image> {
		let mut data = Vec::new();
		let mut encoder = png::Encoder::new(&mut data, self.side, self.side);
		encoder.set_color(png::ColorType::Rgba);
		encoder.set_depth(png::BitDepth::Eight);
		let written = encoder.write_header().and_then(|mut writer| {
			writer.write_image_data(&self.rgba)?;
			writer.finish()
		});
		if let Err(e) = written {
			debug!("encoding an icon failed: {e}");
			return None;
		}
		(data.len() as u64 <= MAX_FILE).then(|| Image {
			mime_type: "image/png".to_owned(),
			data,
		})
	}
}

#[derive(Debug, PartialEq, Eq, Default)]
pub struct Own {
	pub name: Option<String>,
	pub pixels: Option<Pixels>,
}

pub enum Building {
	Open(Own),
	Set(Arc<Own>),
}

impl Building {
	fn set(&mut self) -> Arc<Own> {
		let own = match self {
			Self::Open(own) => Arc::new(std::mem::take(own)),
			Self::Set(own) => own.clone(),
		};
		*self = Self::Set(own.clone());
		own
	}
}

// https://github.com/Smithay/smithay/blob/v0.7.1/src/wayland/shm/mod.rs#L496
pub fn offer(display: &DisplayHandle) {
	display.create_global::<State, XdgToplevelIconManagerV1, ()>(1, ());
}

impl GlobalDispatch<XdgToplevelIconManagerV1, ()> for State {
	fn bind(
		_: &mut Self,
		_: &DisplayHandle,
		_: &Client,
		manager: New<XdgToplevelIconManagerV1>,
		(): &(),
		init: &mut DataInit<'_, Self>,
	) {
		let manager = init.init(manager, ());
		manager.icon_size(SIZE as i32);
		manager.done();
	}
}

impl Dispatch<XdgToplevelIconManagerV1, ()> for State {
	fn request(
		state: &mut Self,
		_: &Client,
		_: &XdgToplevelIconManagerV1,
		request: xdg_toplevel_icon_manager_v1::Request,
		(): &(),
		_: &DisplayHandle,
		init: &mut DataInit<'_, Self>,
	) {
		use xdg_toplevel_icon_manager_v1::Request;
		match request {
			Request::CreateIcon { id } => {
				init.init(id, Mutex::new(Building::Open(Own::default())));
			}
			Request::SetIcon { toplevel, icon } => {
				let own = icon
					.and_then(|icon| {
						let building = icon.data::<Mutex<Building>>()?;
						Some(building.lock().expect("not poisoned").set())
					})
					.unwrap_or_default();
				let toplevel = state.xdg_shell.get_toplevel(&toplevel);
				if let (Some(toplevel), Some(windows)) = (toplevel, &mut state.windows) {
					windows.set_icon(toplevel.wl_surface(), own);
				}
			}
			_ => {}
		}
	}
}

impl Dispatch<XdgToplevelIconV1, Mutex<Building>> for State {
	fn request(
		_: &mut Self,
		_: &Client,
		icon: &XdgToplevelIconV1,
		request: xdg_toplevel_icon_v1::Request,
		building: &Mutex<Building>,
		_: &DisplayHandle,
		_: &mut DataInit<'_, Self>,
	) {
		use xdg_toplevel_icon_v1::{Error, Request};
		if matches!(request, Request::Destroy) {
			return;
		}
		let mut building = building.lock().expect("not poisoned");
		let Building::Open(own) = &mut *building else {
			icon.post_error(Error::Immutable, "the icon was set on a toplevel already");
			return;
		};
		match request {
			Request::SetName { icon_name } => own.name = Some(icon_name),
			Request::AddBuffer { buffer, .. } => match Pixels::read(&buffer) {
				Ok(pixels) => {
					let better = |old: &Pixels| pixels.rank() <= old.rank();
					if own.pixels.as_ref().is_none_or(better) {
						own.pixels = Some(pixels);
					}
				}
				Err(Unusable::Invalid) => {
					icon.post_error(Error::InvalidBuffer, "the buffer is not a square of wl_shm");
				}
				Err(Unusable::Unsupported) => debug!("an icon of an application can't be shown"),
			},
			_ => {}
		}
	}
}
