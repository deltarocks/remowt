use std::ffi::c_void;
use std::io;
use std::num::NonZeroUsize;
use std::os::fd::{AsFd, OwnedFd};
use std::ptr::NonNull;

use nix::fcntl::{FcntlArg, SealFlag, fcntl};
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};
use nix::unistd::ftruncate;

/// One more than the frames that a compositor sends before one was shown.
pub(super) const PICTURES: usize = 4;

/// Pictures of one size that the viewer and its decoder share.
pub(super) struct Memory {
	at: NonNull<c_void>,
	len: NonZeroUsize,
	picture: usize,
}

// SAFETY: it is only an address, and all accesses are through raw pointers.
unsafe impl Send for Memory {}
// SAFETY: as above.
unsafe impl Sync for Memory {}

fn sizes(width: u32, height: u32) -> io::Result<(usize, NonZeroUsize)> {
	let picture = (width as usize).checked_mul(height as usize);
	let len = picture.and_then(|picture| picture.checked_mul(PICTURES * size_of::<u32>()));
	picture
		.zip(len.and_then(NonZeroUsize::new))
		.ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

impl Memory {
	/// The decoder can't change how large it is, which would crash the viewer.
	pub(super) fn new(width: u32, height: u32) -> io::Result<(Self, OwnedFd)> {
		let (_, len) = sizes(width, height)?;
		let flags = MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING;
		let file = memfd_create("remowt-video", flags)?;
		ftruncate(&file, len.get().try_into().map_err(io::Error::other)?)?;
		let seals = SealFlag::F_SEAL_SHRINK | SealFlag::F_SEAL_GROW | SealFlag::F_SEAL_SEAL;
		fcntl(&file, FcntlArg::F_ADD_SEALS(seals))?;
		Ok((Self::map(&file, width, height)?, file))
	}

	pub(super) fn map(file: impl AsFd, width: u32, height: u32) -> io::Result<Self> {
		let (picture, len) = sizes(width, height)?;
		let protection = ProtFlags::PROT_READ | ProtFlags::PROT_WRITE;
		// SAFETY: a new mapping, which nothing else knows of.
		let at = unsafe { mmap(None, len, protection, MapFlags::MAP_SHARED, file, 0)? };
		Ok(Self { at, len, picture })
	}

	/// The first pixel of a picture, which is followed by the others.
	pub(super) fn picture(&self, index: usize) -> (*mut u32, usize) {
		assert!(index < PICTURES);
		let first = self.at.cast::<u32>().as_ptr();
		(first.wrapping_add(index * self.picture), self.picture)
	}
}

impl Drop for Memory {
	fn drop(&mut self) {
		// SAFETY: it was mapped with this length, and pointers into it don't outlive `self`.
		let _ = unsafe { munmap(self.at, self.len.get()) };
	}
}
