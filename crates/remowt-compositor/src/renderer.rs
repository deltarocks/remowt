use std::cell::RefCell;
use std::io;
use std::ops::Range;
use std::path::PathBuf;

use smithay::backend::allocator::dmabuf::{
	Dmabuf, DmabufMapping, DmabufMappingMode, DmabufSyncFlags, WeakDmabuf,
};
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::{Buffer as _, Format, Fourcc, Modifier};
use smithay::backend::renderer::pixman::{
	PixmanError, PixmanFrame, PixmanRenderer, PixmanTarget, PixmanTexture,
};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{
	Bind, ContextId, DebugFlags, ImportDma, ImportDmaWl, ImportMem, ImportMemWl, Offscreen,
	Renderer, RendererSuper, TextureFilter,
};
use smithay::reexports::pixman::Image;
use smithay::reexports::rustix::fs::{SeekFrom, seek};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::utils::{Buffer, Physical, Rectangle, Size, Transform};
use smithay::wayland::compositor::SurfaceData;
use smithay::wayland::dmabuf::get_dmabuf;
use tracing::{debug, info, warn};

use crate::amdgpu::Copier;
use crate::stream::copy_rows;

const PIXEL: usize = 4;
const FORMATS: [Fourcc; 4] = [
	Fourcc::Argb8888,
	Fourcc::Xrgb8888,
	Fourcc::Abgr8888,
	Fourcc::Xbgr8888,
];

/// Draws on the CPU, as [`PixmanRenderer`] does, but keeps a copy of buffers of the GPU in ordinary
/// memory, since drawing from them takes about fifty times as long.
#[derive(Debug)]
pub struct CpuRenderer {
	inner: PixmanRenderer,
	mapped: Vec<(WeakDmabuf, DmabufMapping)>,
	card: Option<PathBuf>,
	copier: Option<Copier>,
}

/// What a surface shows, in ordinary memory.
struct Shadow {
	format: Fourcc,
	size: Size<i32, Buffer>,
	pixels: Vec<u8>,
	texture: PixmanTexture,
}

/// Where the picture is in the memory of a buffer, once it is known to be there.
#[derive(Clone, Copy)]
struct Layout {
	offset: usize,
	stride: usize,
	height: usize,
}

impl Layout {
	fn of(dmabuf: &Dmabuf) -> Option<Self> {
		let size = dmabuf.size();
		let format = dmabuf.format();
		let layout = Self {
			offset: dmabuf.offsets().next()? as usize,
			stride: dmabuf.strides().next()? as usize,
			height: usize::try_from(size.h).ok()?,
		};
		let row = usize::try_from(size.w).ok()?.checked_mul(PIXEL)?;
		let end = layout.stride.checked_mul(layout.height)?;
		let end = u64::try_from(end.checked_add(layout.offset)?).ok()?;
		let memory = seek(dmabuf.handles().next()?, SeekFrom::End(0)).ok()?;

		let sound = dmabuf.num_planes() == 1
			&& FORMATS.contains(&format.code)
			&& format.modifier == Modifier::Linear
			&& row > 0
			&& layout.height > 0
			&& row <= layout.stride
			&& end <= memory;
		sound.then_some(layout)
	}
}

impl CpuRenderer {
	pub fn new() -> Result<Self, PixmanError> {
		Ok(Self {
			inner: PixmanRenderer::new()?,
			mapped: Vec::new(),
			card: None,
			copier: None,
		})
	}

	/// Lets the card copy its buffers itself, if it can.
	pub fn copy_with(&mut self, card: PathBuf) {
		self.card = Some(card);
		self.reopen_copier();
	}

	fn reopen_copier(&mut self) {
		let Some(card) = &self.card else { return };
		self.copier = match Copier::open(card) {
			Ok(copier) => Some(copier),
			Err(e) => {
				info!("buffers of the gpu are read by the processor: {e}");
				None
			}
		};
	}

	pub fn gpu_formats() -> FormatSet {
		FORMATS
			.into_iter()
			.map(|code| Format {
				code,
				modifier: Modifier::Linear,
			})
			.collect()
	}

	fn mapping(&self, dmabuf: &Dmabuf) -> Option<*const u8> {
		let wanted = dmabuf.weak();
		let (_, mapping) = self.mapped.iter().find(|(of, _)| *of == wanted)?;
		Some(mapping.ptr().cast_const().cast())
	}

	fn map(&mut self, dmabuf: &Dmabuf) -> Result<(), PixmanError> {
		self.mapped.retain(|(of, _)| !of.is_gone());
		// Only a buffer of the kernel knows this. Any other file could be cut short while it is read.
		dmabuf.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ)?;
		dmabuf.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ)?;
		let mapping = dmabuf.map_plane(0, DmabufMappingMode::READ)?;
		self.mapped.push((dmabuf.weak(), mapping));
		Ok(())
	}

	fn copy_out(
		&mut self,
		dmabuf: &Dmabuf,
		layout: Layout,
		rows: Range<usize>,
	) -> io::Result<*const u8> {
		let (Some(copier), Some(handle)) = (&mut self.copier, dmabuf.handles().next()) else {
			return Err(io::ErrorKind::Unsupported.into());
		};
		let at = |row: usize| (layout.offset + row * layout.stride) as u64;
		let memory = copier.copy(handle, at(rows.start)..at(rows.end))?;
		Ok(memory.wrapping_add(layout.offset))
	}

	/// Whether applications may use the buffer.
	pub fn accepts(&mut self, dmabuf: &Dmabuf) -> bool {
		let Some(layout) = Layout::of(dmabuf) else {
			return false;
		};
		match self.copy_out(dmabuf, layout, 0..1) {
			Ok(_) => true,
			Err(e) => {
				debug!("the card doesn't copy the buffer: {e}");
				self.map(dmabuf).is_ok()
			}
		}
	}

	/// Passes `read` the first row of the picture, of which the given rows can be read.
	fn with_rows(
		&mut self,
		dmabuf: &Dmabuf,
		layout: Layout,
		rows: Range<usize>,
		read: impl FnOnce(*const u8),
	) -> Result<(), PixmanError> {
		if let Some(at) = self.mapping(dmabuf) {
			dmabuf.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ)?;
			read(at);
			dmabuf.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ)?;
			return Ok(());
		}
		match self.copy_out(dmabuf, layout, rows) {
			Ok(at) => read(at),
			Err(e) => {
				warn!("the card failed to copy a buffer: {e}");
				self.reopen_copier();
				return Err(PixmanError::ImportFailed);
			}
		}
		Ok(())
	}

	fn shadow(
		&mut self,
		dmabuf: &Dmabuf,
		shadow: &mut Option<Shadow>,
		damage: &[Rectangle<i32, Buffer>],
	) -> Result<PixmanTexture, PixmanError> {
		let size = dmabuf.size();
		let format = dmabuf.format().code;
		let whole = Rectangle::from_size(size);
		let layout = Layout::of(dmabuf).ok_or(PixmanError::ImportFailed)?;
		let to_stride = size.w as usize * PIXEL;

		let fits = |s: &Shadow| s.size == size && s.format == format;
		let mut kept = shadow.take().filter(fits);
		let changed: Vec<_> = match &kept {
			Some(_) => damage
				.iter()
				.filter_map(|rect| rect.intersection(whole))
				.filter(|rect| !rect.is_empty())
				.collect(),
			None => vec![whole],
		};
		let mut pixels = match &mut kept {
			Some(kept) => std::mem::take(&mut kept.pixels),
			None => vec![0; to_stride * size.h as usize],
		};

		let top = changed.iter().map(|rect| rect.loc.y).min();
		let bottom = changed.iter().map(|rect| rect.loc.y + rect.size.h).max();
		if let (Some(top), Some(bottom)) = (top, bottom) {
			self.with_rows(dmabuf, layout, top as usize..bottom as usize, |from| {
				for rect in &changed {
					let (x, y) = (rect.loc.x as usize * PIXEL, rect.loc.y as usize);
					// SAFETY: the rectangle lies within the rows asked for, whose memory `Layout`
					// has checked, and `pixels` has the same rows without a gap between them.
					unsafe {
						copy_rows(
							from.add(y * layout.stride + x),
							layout.stride,
							pixels.as_mut_ptr().add(y * to_stride + x),
							to_stride,
							rect.size.w as usize * PIXEL,
							rect.size.h as usize,
						);
					}
				}
			})?;
		}

		let texture = match kept {
			Some(kept) => {
				for rect in changed {
					self.inner.update_memory(&kept.texture, &pixels, rect)?;
				}
				kept.texture
			}
			None => self.inner.import_memory(&pixels, format, size, false)?,
		};
		*shadow = Some(Shadow {
			format,
			size,
			pixels,
			texture: texture.clone(),
		});
		Ok(texture)
	}
}

impl RendererSuper for CpuRenderer {
	type Error = PixmanError;
	type TextureId = PixmanTexture;
	type Framebuffer<'buffer> = PixmanTarget<'buffer>;
	type Frame<'frame, 'buffer>
		= PixmanFrame<'frame, 'buffer>
	where
		'buffer: 'frame;
}

impl Renderer for CpuRenderer {
	fn context_id(&self) -> ContextId<PixmanTexture> {
		self.inner.context_id()
	}

	fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), PixmanError> {
		self.inner.downscale_filter(filter)
	}

	fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), PixmanError> {
		self.inner.upscale_filter(filter)
	}

	fn set_debug_flags(&mut self, flags: DebugFlags) {
		self.inner.set_debug_flags(flags);
	}

	fn debug_flags(&self) -> DebugFlags {
		self.inner.debug_flags()
	}

	fn render<'frame, 'buffer>(
		&'frame mut self,
		target: &'frame mut PixmanTarget<'buffer>,
		output_size: Size<i32, Physical>,
		transform: Transform,
	) -> Result<PixmanFrame<'frame, 'buffer>, PixmanError>
	where
		'buffer: 'frame,
	{
		self.inner.render(target, output_size, transform)
	}

	fn wait(&mut self, sync: &SyncPoint) -> Result<(), PixmanError> {
		self.inner.wait(sync)
	}

	fn cleanup_texture_cache(&mut self) -> Result<(), PixmanError> {
		self.inner.cleanup_texture_cache()
	}
}

impl ImportMemWl for CpuRenderer {
	fn import_shm_buffer(
		&mut self,
		buffer: &WlBuffer,
		surface: Option<&SurfaceData>,
		damage: &[Rectangle<i32, Buffer>],
	) -> Result<PixmanTexture, PixmanError> {
		self.inner.import_shm_buffer(buffer, surface, damage)
	}
}

impl ImportMem for CpuRenderer {
	fn import_memory(
		&mut self,
		data: &[u8],
		format: Fourcc,
		size: Size<i32, Buffer>,
		flipped: bool,
	) -> Result<PixmanTexture, PixmanError> {
		self.inner.import_memory(data, format, size, flipped)
	}

	fn update_memory(
		&mut self,
		texture: &PixmanTexture,
		data: &[u8],
		region: Rectangle<i32, Buffer>,
	) -> Result<(), PixmanError> {
		self.inner.update_memory(texture, data, region)
	}

	fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>> {
		self.inner.mem_formats()
	}
}

impl ImportDma for CpuRenderer {
	fn import_dmabuf(
		&mut self,
		dmabuf: &Dmabuf,
		damage: Option<&[Rectangle<i32, Buffer>]>,
	) -> Result<PixmanTexture, PixmanError> {
		self.shadow(dmabuf, &mut None, damage.unwrap_or_default())
	}
}

impl ImportDmaWl for CpuRenderer {
	fn import_dma_buffer(
		&mut self,
		buffer: &WlBuffer,
		surface: Option<&SurfaceData>,
		damage: &[Rectangle<i32, Buffer>],
	) -> Result<PixmanTexture, PixmanError> {
		let dmabuf = get_dmabuf(buffer).map_err(|_| PixmanError::ImportFailed)?;
		let Some(surface) = surface else {
			return self.import_dmabuf(dmabuf, None);
		};
		surface
			.data_map
			.insert_if_missing(|| RefCell::new(None::<Shadow>));
		let shadow = surface
			.data_map
			.get::<RefCell<Option<Shadow>>>()
			.expect("inserted above");
		self.shadow(dmabuf, &mut shadow.borrow_mut(), damage)
	}
}

impl Bind<Image<'static, 'static>> for CpuRenderer {
	fn bind<'a>(
		&mut self,
		target: &'a mut Image<'static, 'static>,
	) -> Result<PixmanTarget<'a>, PixmanError> {
		self.inner.bind(target)
	}
}

impl Offscreen<Image<'static, 'static>> for CpuRenderer {
	fn create_buffer(
		&mut self,
		format: Fourcc,
		size: Size<i32, Buffer>,
	) -> Result<Image<'static, 'static>, PixmanError> {
		self.inner.create_buffer(format, size)
	}
}
