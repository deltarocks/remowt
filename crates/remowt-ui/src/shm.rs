use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsFd as _;

use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_client::protocol::{
	wl_buffer::WlBuffer, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool,
};
use wayland_client::{Dispatch, QueueHandle};

pub fn buffer<D>(
	shm: &WlShm,
	qh: &QueueHandle<D>,
	width: usize,
	height: usize,
	pixels: &[u32],
) -> io::Result<WlBuffer>
where
	D: Dispatch<WlBuffer, ()> + Dispatch<WlShmPool, ()> + 'static,
{
	let bytes: Vec<u8> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
	let fd = memfd_create(c"remowt-ui", MFdFlags::MFD_CLOEXEC)?;
	let mut file = File::from(fd);
	file.write_all(&bytes)?;
	let pool = shm.create_pool(file.as_fd(), bytes.len() as i32, qh, ());
	let buffer = pool.create_buffer(
		0,
		width as i32,
		height as i32,
		width as i32 * 4,
		wl_shm::Format::Argb8888,
		qh,
		(),
	);
	pool.destroy();
	Ok(buffer)
}
