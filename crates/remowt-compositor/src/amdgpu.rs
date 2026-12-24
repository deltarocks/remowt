//! Copies buffers with the copy engine of an AMD card, through the kernel's interface alone.
//!
//! Buffers live in the memory of the card, which the processor reads a hundred times slower than
//! its own, or not at all: those of Vulkan applications refuse to be mapped.
//!
//! The structures are those of `include/uapi/drm/amdgpu_drm.h` in the kernel, and the packets those
//! of `sdma_v4_0_emit_copy_buffer` and its successors.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::fd::{AsRawFd as _, BorrowedFd};
use std::path::Path;
use std::ptr::null_mut;
use std::time::Duration;

use smithay::reexports::rustix::fs::{SeekFrom, seek};
use smithay::reexports::rustix::ioctl::{Opcode, Updater, ioctl, opcode};
use smithay::reexports::rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use smithay::reexports::rustix::time::{ClockId, clock_gettime};

const DRM: u8 = b'd';
const COPY_ENGINE: u32 = 2;
/// Since then the length in a packet is one less than the bytes copied.
const OLDEST_ENGINE: u32 = 4;
const SYSTEM_MEMORY: u64 = 2;
/// Readable, writable, executable, and not cached by the card.
const ACCESS: u32 = 1 << 1 | 1 << 2 | 1 << 3 | 4 << 5;
const MAP: u32 = 1;
const UNMAP: u32 = 2;

const GRANULE: u64 = 64 * 1024;
const COMMANDS_AT: u64 = 1 << 32;
const STAGING_AT: u64 = 2 << 32;
const SOURCE_AT: u64 = 64 << 32;
const LARGEST_SOURCE: u64 = 1 << 32;

const COPY: u32 = 1;
const PACKET_BYTES: u64 = 0x3f_ff00;
const PADDING_WORDS: usize = 8;
const COMMAND_WORDS: usize = GRANULE as usize / 4;

const PATIENCE: Duration = Duration::from_secs(1);

#[repr(C)]
#[derive(Default)]
struct Version {
	version: [i32; 3],
	name_size: usize,
	name: usize,
	date_size: usize,
	date: usize,
	description_size: usize,
	description: usize,
}

#[repr(C)]
#[derive(Default)]
struct PrimeHandle {
	handle: u32,
	flags: u32,
	fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct GemClose {
	handle: u32,
	pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct GemCreate {
	size_or_handle: u64,
	alignment: u64,
	domains: u64,
	flags: u64,
}

#[repr(C)]
#[derive(Default)]
struct GemVa {
	handle: u32,
	pad: u32,
	operation: u32,
	flags: u32,
	address: u64,
	offset: u64,
	size: u64,
	timeline_point: u64,
	timeline_syncobj: u32,
	syncobjs: u32,
	syncobj_handles: u64,
}

#[repr(C)]
#[derive(Default)]
struct Context {
	operation_or_id: u32,
	flags: u32,
	id: u32,
	priority: i32,
}

#[repr(C)]
#[derive(Default)]
struct Info {
	to: u64,
	size: u32,
	query: u32,
	engine: u32,
	instance: u32,
	pad: [u32; 2],
}

#[repr(C)]
#[derive(Default)]
struct Engine {
	major: u32,
	minor: u32,
	capabilities: u64,
	start_alignment: u32,
	size_alignment: u32,
	rings: u32,
	discovery: u32,
}

#[repr(C)]
struct Chunk {
	id: u32,
	words: u32,
	data: u64,
}

#[repr(C)]
#[derive(Default)]
struct Commands {
	pad: u32,
	flags: u32,
	address: u64,
	bytes: u32,
	engine: u32,
	instance: u32,
	ring: u32,
}

#[repr(C)]
struct Buffers {
	operation: u32,
	list: u32,
	count: u32,
	entry_size: u32,
	entries: u64,
}

#[repr(C)]
#[derive(Default)]
struct Submit {
	context_or_ticket: u64,
	chunks: u32,
	flags: u32,
	chunk_pointers: u64,
}

#[repr(C)]
#[derive(Default)]
struct Wait {
	ticket_or_status: u64,
	until: u64,
	engine: u32,
	instance: u32,
	ring: u32,
	context: u32,
}

const VERSION: Opcode = opcode::read_write::<Version>(DRM, 0x00);
const GEM_CLOSE: Opcode = opcode::write::<GemClose>(DRM, 0x09);
const PRIME_FD_TO_HANDLE: Opcode = opcode::read_write::<PrimeHandle>(DRM, 0x2e);
const GEM_CREATE: Opcode = opcode::read_write::<GemCreate>(DRM, 0x40);
const GEM_MMAP: Opcode = opcode::read_write::<u64>(DRM, 0x41);
const CONTEXT: Opcode = opcode::read_write::<Context>(DRM, 0x42);
const SUBMIT: Opcode = opcode::read_write::<Submit>(DRM, 0x44);
const INFO: Opcode = opcode::write::<Info>(DRM, 0x45);
const GEM_VA: Opcode = opcode::write::<GemVa>(DRM, 0x48);
const WAIT: Opcode = opcode::read_write::<Wait>(DRM, 0x49);

const ALLOCATE_CONTEXT: u32 = 1;
const ENGINE_INFO: u32 = 0x02;
const COMMANDS_CHUNK: u32 = 0x01;
const BUFFERS_CHUNK: u32 = 0x06;

/// # Safety
///
/// `T` has to be the structure that the kernel expects for `CODE`, and its pointers valid.
unsafe fn call<const CODE: Opcode, T>(card: &File, value: &mut T) -> io::Result<()> {
	// SAFETY: the caller vouches for it.
	unsafe { ioctl(card, Updater::<CODE, T>::new(value)) }?;
	Ok(())
}

/// Every driver has requests of its own with the same numbers.
fn is_amdgpu(card: &File) -> io::Result<bool> {
	const DRIVER: &[u8] = b"amdgpu";

	let mut name = [0u8; 32];
	let mut version = Version {
		name_size: name.len(),
		name: name.as_mut_ptr().expose_provenance(),
		..Version::default()
	};
	// SAFETY: the kernel writes no more than `name_size` bytes to `name`.
	unsafe { call::<VERSION, _>(card, &mut version)? };
	Ok(version.name_size == DRIVER.len() && name.starts_with(DRIVER))
}

fn address_of<T>(value: &T) -> u64 {
	std::ptr::from_ref(value).expose_provenance() as u64
}

fn words_of<T>() -> u32 {
	(size_of::<T>() / 4) as u32
}

fn map(card: &File, handle: u32, address: u64, size: u64, operation: u32) -> io::Result<()> {
	let mut va = GemVa {
		handle,
		operation,
		flags: ACCESS,
		address,
		size,
		..GemVa::default()
	};
	// SAFETY: the structure has no pointers.
	unsafe { call::<GEM_VA, _>(card, &mut va) }
}

fn close(card: &File, handle: u32) {
	let mut close = GemClose { handle, pad: 0 };
	// SAFETY: the structure has no pointers.
	let _ = unsafe { call::<GEM_CLOSE, _>(card, &mut close) };
}

/// Memory of the system that both the processor and the card see.
#[derive(Debug)]
struct Shared {
	handle: u32,
	at: *mut c_void,
	size: u64,
}

impl Shared {
	fn new(card: &File, address: u64, size: u64) -> io::Result<Self> {
		let size = size.next_multiple_of(GRANULE);
		let mut create = GemCreate {
			size_or_handle: size,
			alignment: GRANULE,
			domains: SYSTEM_MEMORY,
			flags: 0,
		};
		// SAFETY: the structure has no pointers.
		unsafe { call::<GEM_CREATE, _>(card, &mut create)? };
		let handle = low(create.size_or_handle);
		Self::mapped(card, handle, address, size).inspect_err(|_| close(card, handle))
	}

	fn mapped(card: &File, handle: u32, address: u64, size: u64) -> io::Result<Self> {
		map(card, handle, address, size, MAP)?;
		let mut offset = [handle, 0];
		// SAFETY: the structure has no pointers, and is as large as the 64 bits of the answer.
		unsafe { call::<GEM_MMAP, _>(card, &mut offset)? };
		let offset = u64::from(offset[0]) | u64::from(offset[1]) << 32;
		let protection = ProtFlags::READ | ProtFlags::WRITE;
		// SAFETY: a new mapping, of which nothing else knows.
		let at = unsafe {
			mmap(
				null_mut(),
				size as usize,
				protection,
				MapFlags::SHARED,
				card,
				offset,
			)?
		};
		Ok(Self { handle, at, size })
	}

	fn free(self, card: &File, address: u64) {
		let _ = map(card, self.handle, address, self.size, UNMAP);
		close(card, self.handle);
	}
}

impl Drop for Shared {
	fn drop(&mut self) {
		// SAFETY: it was mapped with this size, and nothing outlives `self`.
		let _ = unsafe { munmap(self.at, self.size as usize) };
	}
}

fn low(value: u64) -> u32 {
	(value & u64::from(u32::MAX)) as u32
}

fn copy_packets(from: u64, to: u64, length: u64) -> Vec<u32> {
	let mut words = Vec::new();
	let mut done = 0;
	while done < length {
		let bytes = (length - done).min(PACKET_BYTES);
		let (from, to) = (from + done, to + done);
		words.extend([
			COPY,
			low(bytes - 1),
			0,
			low(from),
			low(from >> 32),
			low(to),
			low(to >> 32),
		]);
		done += bytes;
	}
	words.resize(words.len().next_multiple_of(PADDING_WORDS), 0);
	words
}

#[derive(Debug)]
pub struct Copier {
	card: File,
	context: u32,
	commands: Shared,
	staging: Option<Shared>,
}

impl Copier {
	/// Fails if the card has no engine for it.
	pub fn open(node: &Path) -> io::Result<Self> {
		let card = OpenOptions::new().read(true).write(true).open(node)?;
		if !is_amdgpu(&card)? {
			return Err(io::ErrorKind::Unsupported.into());
		}

		let mut engine = Engine::default();
		let mut info = Info {
			to: std::ptr::from_mut(&mut engine).expose_provenance() as u64,
			size: size_of::<Engine>() as u32,
			query: ENGINE_INFO,
			engine: COPY_ENGINE,
			..Info::default()
		};
		// SAFETY: the kernel writes no more than `size` bytes to `engine`.
		unsafe { call::<INFO, _>(&card, &mut info)? };
		if engine.major < OLDEST_ENGINE || engine.rings == 0 {
			return Err(io::ErrorKind::Unsupported.into());
		}

		let mut context = Context {
			operation_or_id: ALLOCATE_CONTEXT,
			..Context::default()
		};
		// SAFETY: the structure has no pointers.
		unsafe { call::<CONTEXT, _>(&card, &mut context)? };

		let commands = Shared::new(&card, COMMANDS_AT, GRANULE)?;
		Ok(Self {
			card,
			context: context.operation_or_id,
			commands,
			staging: None,
		})
	}

	/// Copies a part of the buffer, and gives the memory where its first byte would be together
	/// with that part, as if it were all there. It is valid until the next copy.
	pub fn copy(&mut self, buffer: BorrowedFd<'_>, part: Range<u64>) -> io::Result<*const u8> {
		let size = seek(buffer, SeekFrom::End(0))?;
		if part.is_empty() || part.end > size || size > LARGEST_SOURCE {
			return Err(io::ErrorKind::InvalidInput.into());
		}
		self.make_room(part.end)?;

		let mut prime = PrimeHandle {
			fd: buffer.as_raw_fd(),
			..PrimeHandle::default()
		};
		// SAFETY: the structure has no pointers.
		unsafe { call::<PRIME_FD_TO_HANDLE, _>(&self.card, &mut prime)? };
		let copied = map(&self.card, prime.handle, SOURCE_AT, size, MAP).and_then(|()| {
			let copied = self.run(prime.handle, &part);
			let unmapped = map(&self.card, prime.handle, SOURCE_AT, size, UNMAP);
			copied.and(unmapped)
		});
		close(&self.card, prime.handle);
		copied?;

		let staging = self.staging.as_ref().expect("made room above");
		Ok(staging.at.cast::<u8>().cast_const())
	}

	fn make_room(&mut self, size: u64) -> io::Result<()> {
		if self.staging.as_ref().is_some_and(|s| s.size >= size) {
			return Ok(());
		}
		if let Some(small) = self.staging.take() {
			small.free(&self.card, STAGING_AT);
		}
		self.staging = Some(Shared::new(&self.card, STAGING_AT, size)?);
		Ok(())
	}

	fn run(&self, source: u32, part: &Range<u64>) -> io::Result<()> {
		let packets = copy_packets(
			SOURCE_AT + part.start,
			STAGING_AT + part.start,
			part.end - part.start,
		);
		assert!(packets.len() <= COMMAND_WORDS, "sources are limited");
		// SAFETY: it fits, as checked, and the card has finished with what was there before.
		unsafe {
			std::ptr::copy_nonoverlapping(packets.as_ptr(), self.commands.at.cast(), packets.len());
		}

		let staging = self.staging.as_ref().expect("made room for the copy");
		let entries = [source, staging.handle, self.commands.handle].map(|handle| [handle, 0u32]);
		let buffers = Buffers {
			operation: u32::MAX,
			list: u32::MAX,
			count: entries.len() as u32,
			entry_size: size_of::<[u32; 2]>() as u32,
			entries: address_of(&entries),
		};
		let commands = Commands {
			address: COMMANDS_AT,
			bytes: size_of_val(packets.as_slice()) as u32,
			engine: COPY_ENGINE,
			..Commands::default()
		};
		let chunks = [
			Chunk {
				id: BUFFERS_CHUNK,
				words: words_of::<Buffers>(),
				data: address_of(&buffers),
			},
			Chunk {
				id: COMMANDS_CHUNK,
				words: words_of::<Commands>(),
				data: address_of(&commands),
			},
		];
		let pointers = [address_of(&chunks[0]), address_of(&chunks[1])];
		let mut submit = Submit {
			context_or_ticket: self.context.into(),
			chunks: pointers.len() as u32,
			flags: 0,
			chunk_pointers: address_of(&pointers),
		};
		// SAFETY: everything pointed to lives until the end of the function.
		unsafe { call::<SUBMIT, _>(&self.card, &mut submit)? };

		let now = clock_gettime(ClockId::Monotonic);
		let now = Duration::new(now.tv_sec as u64, now.tv_nsec as u32);
		let mut wait = Wait {
			ticket_or_status: submit.context_or_ticket,
			until: (now + PATIENCE).as_nanos() as u64,
			engine: COPY_ENGINE,
			context: self.context,
			..Wait::default()
		};
		// SAFETY: the structure has no pointers.
		unsafe { call::<WAIT, _>(&self.card, &mut wait)? };
		if wait.ticket_or_status != 0 {
			return Err(io::ErrorKind::TimedOut.into());
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::{
		COMMAND_WORDS, Chunk, Commands, Context, Engine, GemCreate, GemVa, Info, LARGEST_SOURCE,
		PACKET_BYTES, Submit, Wait, copy_packets,
	};

	#[test]
	fn structures_are_as_large_as_those_of_the_kernel() {
		assert_eq!(size_of::<GemCreate>(), 32);
		assert_eq!(size_of::<GemVa>(), 64);
		assert_eq!(size_of::<Context>(), 16);
		assert_eq!(size_of::<Info>(), 32);
		assert_eq!(size_of::<Engine>(), 32);
		assert_eq!(size_of::<Chunk>(), 16);
		assert_eq!(size_of::<Commands>(), 32);
		assert_eq!(size_of::<Submit>(), 24);
		assert_eq!(size_of::<Wait>(), 32);
	}

	#[test]
	fn a_long_copy_is_split() {
		let words = copy_packets(1 << 32, 2 << 32, PACKET_BYTES + 5);
		assert_eq!(words.len(), 16);
		assert_eq!(&words[..7], [1, 0x3f_feff, 0, 0, 1, 0, 2]);
		assert_eq!(&words[7..14], [1, 4, 0, 0x3f_ff00, 1, 0x3f_ff00, 2]);
		assert_eq!(&words[14..], [0, 0]);
	}

	#[test]
	fn the_largest_copy_fits() {
		assert!(copy_packets(0, 0, LARGEST_SOURCE).len() <= COMMAND_WORDS);
	}
}
