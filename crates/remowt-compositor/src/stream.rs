//! Reading memory that the processor doesn't cache, as that of a graphics card.

/// Copies `rows` rows of `width` bytes.
///
/// # Safety
///
/// `from` has to be readable and `to` writable for `rows` rows that start `from_stride` and
/// `to_stride` bytes apart, and they must not overlap.
pub unsafe fn copy_rows(
	from: *const u8,
	from_stride: usize,
	to: *mut u8,
	to_stride: usize,
	width: usize,
	rows: usize,
) {
	for row in 0..rows {
		// SAFETY: the caller vouches for every row.
		unsafe { copy(from.add(row * from_stride), to.add(row * to_stride), width) };
	}
}

#[cfg(target_arch = "x86_64")]
unsafe fn copy(from: *const u8, to: *mut u8, len: usize) {
	const LINE: usize = 64;

	let head = from.align_offset(LINE).min(len);
	let lines = (len - head) / LINE;
	let tail = head + lines * LINE;
	// SAFETY: the parts are within the `len` bytes that the caller vouches for.
	unsafe {
		if !std::arch::is_x86_feature_detected!("sse4.1") {
			std::ptr::copy_nonoverlapping(from, to, len);
			return;
		}
		std::ptr::copy_nonoverlapping(from, to, head);
		stream_lines(from.add(head), to.add(head), lines);
		std::ptr::copy_nonoverlapping(from.add(tail), to.add(tail), len - tail);
	}
}

/// Ordinary loads fetch uncached memory a few bytes at a time. These fetch whole lines.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream_lines(from: *const u8, to: *mut u8, lines: usize) {
	use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};

	let from = from.cast::<__m128i>().cast_mut();
	let to = to.cast::<__m128i>();
	for line in 0..lines {
		// SAFETY: the caller vouches for the lines, and `from` is aligned to them.
		unsafe {
			let parts = [0, 1, 2, 3].map(|part| _mm_stream_load_si128(from.add(line * 4 + part)));
			for (part, value) in parts.into_iter().enumerate() {
				_mm_storeu_si128(to.add(line * 4 + part), value);
			}
		}
	}
}

#[cfg(not(target_arch = "x86_64"))]
unsafe fn copy(from: *const u8, to: *mut u8, len: usize) {
	// SAFETY: the caller vouches for it.
	unsafe { std::ptr::copy_nonoverlapping(from, to, len) };
}

#[cfg(test)]
mod tests {
	use super::copy_rows;

	#[test]
	fn every_alignment_and_length_is_copied_exactly() {
		let from: Vec<u8> = (0..4096u32).map(|i| (i * 7 + 3) as u8).collect();
		for start in 0..70 {
			for width in [0, 1, 15, 16, 63, 64, 65, 200] {
				let mut to = vec![0xee; 3 * 300 + 8];
				// SAFETY: three rows of at most 200 bytes, 1000 and 300 apart, fit both.
				unsafe {
					copy_rows(
						from.as_ptr().add(start),
						1000,
						to.as_mut_ptr().add(5),
						300,
						width,
						3,
					);
				}
				for row in 0..3 {
					let expected = &from[start + row * 1000..][..width];
					assert_eq!(&to[5 + row * 300..][..width], expected);
					assert_eq!(to[5 + row * 300 + width], 0xee);
				}
				assert_eq!(to[4], 0xee);
			}
		}
	}
}
