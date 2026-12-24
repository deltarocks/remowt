//! Between the pixels of windows and BT.709 with the full range and a quarter of the colours.

pub fn planes_len(width: usize, height: usize) -> usize {
	width * height * 3 / 2
}

/// Fills the planes of a picture with even sides, one after another. Gives whether all pixels were
/// opaque, as the planes have no place for anything else.
pub fn to_planes(pixels: &[u32], width: usize, planes: &mut [u8]) -> bool {
	let height = pixels.len() / width;
	let (luma, chroma) = planes.split_at_mut(width * height);
	let (blue, red) = chroma.split_at_mut(width * height / 4);
	let mut all = u32::MAX;
	let rows = pixels.chunks_exact(width * 2);
	let chroma = blue
		.chunks_exact_mut(width / 2)
		.zip(red.chunks_exact_mut(width / 2));
	for ((from, luma), (blue, red)) in rows.zip(luma.chunks_exact_mut(width * 2)).zip(chroma) {
		for (pixel, luma) in from.iter().zip(luma) {
			let [r, g, b] = channels(*pixel);
			*luma = ((54 * r + 183 * g + 19 * b + 128) >> 8) as u8;
			all &= pixel;
		}
		let (upper, lower) = from.split_at(width);
		let pairs = upper
			.as_chunks::<2>()
			.0
			.iter()
			.zip(lower.as_chunks::<2>().0);
		for ((upper, lower), (blue, red)) in pairs.zip(blue.iter_mut().zip(red)) {
			let of = |shift: u32| -> i32 {
				let sum =
					|pixels: &[u32; 2]| (pixels[0] >> shift & 0xff) + (pixels[1] >> shift & 0xff);
				(sum(upper) + sum(lower)) as i32
			};
			let (r, g, b) = (of(16), of(8), of(0));
			*blue = clamp(((-29 * r - 99 * g + 128 * b + 512) >> 10) + 128);
			*red = clamp(((128 * r - 116 * g - 12 * b + 512) >> 10) + 128);
		}
	}
	all >> 24 == 0xff
}

fn channels(pixel: u32) -> [i32; 3] {
	[16, 8, 0].map(|shift| (pixel >> shift & 0xff) as i32)
}

fn clamp(value: i32) -> u8 {
	value.clamp(0, 255) as u8
}

pub struct Planes<'a> {
	pub luma: &'a [u8],
	pub blue: &'a [u8],
	pub red: &'a [u8],
	pub luma_stride: usize,
	pub chroma_stride: usize,
}

pub fn from_planes(planes: &Planes<'_>, width: usize, pixels: &mut [u32]) {
	for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
		let luma = &planes.luma[y * planes.luma_stride..][..width];
		let chroma = y / 2 * planes.chroma_stride;
		let blue = &planes.blue[chroma..][..width / 2];
		let red = &planes.red[chroma..][..width / 2];
		let pairs = row
			.as_chunks_mut::<2>()
			.0
			.iter_mut()
			.zip(luma.as_chunks::<2>().0);
		for ((to, luma), (blue, red)) in pairs.zip(blue.iter().zip(red)) {
			let (cb, cr) = (i32::from(*blue) - 128, i32::from(*red) - 128);
			let r = (403 * cr + 128) >> 8;
			let g = (-48 * cb - 120 * cr + 128) >> 8;
			let b = (475 * cb + 128) >> 8;
			for (to, luma) in to.iter_mut().zip(luma) {
				let [r, g, b] = [r, g, b].map(|c| u32::from(clamp(i32::from(*luma) + c)));
				*to = 0xff00_0000 | r << 16 | g << 8 | b;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{Planes, from_planes, planes_len, to_planes};

	fn round_trip(pixels: &[u32], width: usize) -> Vec<u32> {
		let height = pixels.len() / width;
		let mut planes = vec![0; planes_len(width, height)];
		assert!(to_planes(pixels, width, &mut planes));
		let (luma, chroma) = planes.split_at(width * height);
		let (blue, red) = chroma.split_at(width * height / 4);
		let planes = Planes {
			luma,
			blue,
			red,
			luma_stride: width,
			chroma_stride: width / 2,
		};
		let mut decoded = vec![0; pixels.len()];
		from_planes(&planes, width, &mut decoded);
		decoded
	}

	#[test]
	fn even_areas_keep_their_colour() {
		for colour in [
			0xff00_0000,
			0xffff_ffff,
			0xffff_0000,
			0xff00_ff00,
			0xff00_00ff,
			0xff12_3456,
			0xff80_8080,
		] {
			for pixel in round_trip(&[colour; 8 * 4], 8) {
				for shift in [0, 8, 16, 24] {
					let (got, wanted) = (pixel >> shift & 0xff, colour >> shift & 0xff);
					assert!(got.abs_diff(wanted) <= 3, "{pixel:x} for {colour:x}");
				}
			}
		}
	}

	#[test]
	fn pixels_stay_where_they_are() {
		let grey = |i: u32| 0xff00_0000 | ((i * 5) * 0x01_0101);
		let pixels: Vec<u32> = (0..48).map(grey).collect();
		for (got, wanted) in round_trip(&pixels, 8).into_iter().zip(pixels) {
			assert!((got & 0xff).abs_diff(wanted & 0xff) <= 1);
		}
	}

	#[test]
	fn a_transparent_pixel_is_noticed() {
		let mut pixels = vec![0xffff_ffff; 16];
		pixels[9] = 0x7fff_ffff;
		assert!(!to_planes(&pixels, 4, &mut [0; 24]));
	}
}
