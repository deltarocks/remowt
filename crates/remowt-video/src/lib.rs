//! VP9 for parts of windows that change all the time, encoded and decoded by libvpx.

use std::ffi::c_int;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::time::Duration;

use crate::colour::{Planes, from_planes, planes_len, to_planes};

mod colour;

/// What the window protocol calls it.
pub const CODEC: &str = "vp9";
const MAX_SIDE: u32 = 16384;
const MAX_THREADS: usize = 4;

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("a picture of {0}x{1} can't be video")]
	Size(u32, u32),
	#[error("the picture isn't opaque")]
	Transparent,
	#[error("libvpx can't start")]
	Start,
	#[error("encoding failed with {0}")]
	Encode(c_int),
	#[error("decoding failed with {0}")]
	Decode(c_int),
	#[error("the video has {0}x{1} pixels in place of {2}x{3}")]
	OtherSize(u32, u32, u32, u32),
}

mod ffi {
	use std::ffi::{c_int, c_uint, c_ulong};

	#[repr(C)]
	pub struct Encoder([u8; 0]);

	#[repr(C)]
	pub struct Decoder([u8; 0]);

	#[repr(C)]
	pub struct Picture {
		pub planes: [*const u8; 3],
		pub strides: [c_int; 3],
		pub width: c_uint,
		pub height: c_uint,
	}

	unsafe extern "C" {
		pub fn remowt_encoder_new(
			width: c_uint,
			height: c_uint,
			threads: c_uint,
			kbit: c_uint,
		) -> *mut Encoder;
		pub fn remowt_encoder_bitrate(encoder: *mut Encoder, kbit: c_uint) -> c_int;
		pub fn remowt_encoder_encode(
			encoder: *mut Encoder,
			pixels: *const u8,
			at: i64,
			lasts: c_ulong,
			data: *mut *const u8,
			len: *mut usize,
		) -> c_int;
		pub fn remowt_encoder_free(encoder: *mut Encoder);
		pub fn remowt_decoder_new(threads: c_uint) -> *mut Decoder;
		pub fn remowt_decoder_decode(
			decoder: *mut Decoder,
			data: *const u8,
			len: c_uint,
			picture: *mut Picture,
		) -> c_int;
		pub fn remowt_decoder_free(decoder: *mut Decoder);
	}
}

/// How many threads a decoder or encoder uses. Reads files the first time, so a process that loses
/// access to them has to call it before.
pub fn threads() -> u32 {
	static THREADS: OnceLock<u32> = OnceLock::new();
	*THREADS.get_or_init(|| {
		let cores = std::thread::available_parallelism().map_or(1, usize::from);
		cores.min(MAX_THREADS) as u32
	})
}

fn checked(width: u32, height: u32) -> Result<(usize, usize), Error> {
	let good = |side: u32| (2..=MAX_SIDE).contains(&side) && side.is_multiple_of(2);
	if good(width) && good(height) {
		Ok((width as usize, height as usize))
	} else {
		Err(Error::Size(width, height))
	}
}

pub struct Encoder {
	vpx: NonNull<ffi::Encoder>,
	width: usize,
	kbit: u32,
	planes: Vec<u8>,
	at: i64,
}

// SAFETY: libvpx doesn't bind an encoder to the thread that made it.
unsafe impl Send for Encoder {}

impl Encoder {
	pub fn new(width: u32, height: u32, kbit: u32) -> Result<Self, Error> {
		let (w, h) = checked(width, height)?;
		// SAFETY: the function has no requirements.
		let vpx = unsafe { ffi::remowt_encoder_new(width, height, threads(), kbit) };
		Ok(Self {
			vpx: NonNull::new(vpx).ok_or(Error::Start)?,
			width: w,
			kbit,
			planes: vec![0; planes_len(w, h)],
			at: 0,
		})
	}

	/// The first picture can be decoded alone, all others after those before them.
	///
	/// # Panics
	///
	/// If the picture has another size than the encoder.
	pub fn encode(
		&mut self,
		pixels: &[u32],
		kbit: u32,
		since_last: Duration,
	) -> Result<Vec<u8>, Error> {
		assert_eq!(planes_len(pixels.len(), 1), self.planes.len());
		if !to_planes(pixels, self.width, &mut self.planes) {
			return Err(Error::Transparent);
		}
		let vpx = self.vpx.as_ptr();
		if self.kbit != kbit {
			// SAFETY: the encoder lives as long as `self`.
			let failed = unsafe { ffi::remowt_encoder_bitrate(vpx, kbit) };
			if failed != 0 {
				return Err(Error::Encode(failed));
			}
			self.kbit = kbit;
		}
		let lasts = since_last.as_millis().clamp(1, 1000) as u32;
		let (mut data, mut len) = (std::ptr::null(), 0);
		// SAFETY: the planes have the size that the encoder was made for.
		let failed = unsafe {
			ffi::remowt_encoder_encode(
				vpx,
				self.planes.as_ptr(),
				self.at,
				lasts.into(),
				&raw mut data,
				&raw mut len,
			)
		};
		self.at += i64::from(lasts);
		if failed != 0 {
			return Err(Error::Encode(failed));
		}
		// SAFETY: the data is valid until the next call with this encoder.
		Ok(unsafe { std::slice::from_raw_parts(data, len) }.to_vec())
	}
}

impl Drop for Encoder {
	fn drop(&mut self) {
		// SAFETY: nothing uses the encoder afterwards.
		unsafe { ffi::remowt_encoder_free(self.vpx.as_ptr()) };
	}
}

/// Has to be dropped after an error, and can't be used for what follows.
pub struct Decoder {
	vpx: NonNull<ffi::Decoder>,
	width: u32,
	height: u32,
}

// SAFETY: libvpx doesn't bind a decoder to the thread that made it.
unsafe impl Send for Decoder {}

impl Decoder {
	pub fn new(width: u32, height: u32) -> Result<Self, Error> {
		checked(width, height)?;
		// SAFETY: the function has no requirements.
		let vpx = unsafe { ffi::remowt_decoder_new(threads()) };
		Ok(Self {
			vpx: NonNull::new(vpx).ok_or(Error::Start)?,
			width,
			height,
		})
	}

	/// Fills `pixels` with the picture.
	///
	/// # Panics
	///
	/// If there is place for a picture of another size.
	pub fn decode(&mut self, data: &[u8], pixels: &mut [u32]) -> Result<(), Error> {
		assert_eq!(pixels.len(), self.width as usize * self.height as usize);
		let len = u32::try_from(data.len()).map_err(|_| Error::Decode(0))?;
		let mut picture = ffi::Picture {
			planes: [std::ptr::null(); 3],
			strides: [0; 3],
			width: 0,
			height: 0,
		};
		// SAFETY: the decoder lives as long as `self`, and the data as long as the call.
		let failed = unsafe {
			ffi::remowt_decoder_decode(self.vpx.as_ptr(), data.as_ptr(), len, &raw mut picture)
		};
		if failed != 0 {
			return Err(Error::Decode(failed));
		}
		if (picture.width, picture.height) != (self.width, self.height) {
			return Err(Error::OtherSize(
				picture.width,
				picture.height,
				self.width,
				self.height,
			));
		}
		let (width, height) = (self.width as usize, self.height as usize);
		let [luma, blue, red] = picture.strides.map(|stride| usize::try_from(stride).ok());
		let (Some(luma), Some(chroma)) = (luma, blue.filter(|_| blue == red)) else {
			return Err(Error::Decode(0));
		};
		if luma < width || chroma < width / 2 {
			return Err(Error::Decode(0));
		}
		let plane = |at: usize, stride: usize, width: usize, height: usize| {
			// SAFETY: libvpx gives planes with this size, valid until the next call with this
			// decoder, and the last row doesn't have to be as long as the stride.
			unsafe { std::slice::from_raw_parts(picture.planes[at], stride * (height - 1) + width) }
		};
		let planes = Planes {
			luma: plane(0, luma, width, height),
			blue: plane(1, chroma, width / 2, height / 2),
			red: plane(2, chroma, width / 2, height / 2),
			luma_stride: luma,
			chroma_stride: chroma,
		};
		from_planes(&planes, width, pixels);
		Ok(())
	}
}

impl Drop for Decoder {
	fn drop(&mut self) {
		// SAFETY: nothing uses the decoder afterwards.
		unsafe { ffi::remowt_decoder_free(self.vpx.as_ptr()) };
	}
}
