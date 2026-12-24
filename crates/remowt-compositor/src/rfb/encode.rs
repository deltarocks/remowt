use std::io;

use flate2::{Compress, Compression, FlushCompress};

use super::Cursor;

const TILE: usize = 64;
const MAX_PALETTE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
	big_endian: bool,
	shifts: [u8; 3],
}

impl Default for PixelFormat {
	fn default() -> Self {
		Self {
			big_endian: false,
			shifts: [16, 8, 0],
		}
	}
}

impl PixelFormat {
	pub fn to_wire(self) -> [u8; 16] {
		let [r, g, b] = self.shifts;
		let big = u8::from(self.big_endian);
		[32, 24, big, 1, 0, 255, 0, 255, 0, 255, r, g, b, 0, 0, 0]
	}

	pub fn from_wire(wire: &[u8]) -> Option<Self> {
		let [
			32,
			_,
			big,
			true_colour,
			0,
			255,
			0,
			255,
			0,
			255,
			r,
			g,
			b,
			_,
			_,
			_,
		] = *wire
		else {
			return None;
		};
		let shifts = [r, g, b];
		(true_colour != 0 && shifts.iter().all(|s| [0, 8, 16, 24].contains(s))).then_some(Self {
			big_endian: big != 0,
			shifts,
		})
	}

	fn pixel(self, argb: u32) -> [u8; 4] {
		let [r, g, b] = self.shifts;
		let value = ((argb >> 16) & 0xff) << r | ((argb >> 8) & 0xff) << g | (argb & 0xff) << b;
		if self.big_endian {
			value.to_be_bytes()
		} else {
			value.to_le_bytes()
		}
	}

	fn compact(self, out: &mut Vec<u8>, argb: u32) {
		let pixel = self.pixel(argb);
		let low = self.shifts.iter().all(|s| *s < 24);
		let high = self.shifts.iter().all(|s| *s >= 8);
		match (low, high, self.big_endian) {
			(true, _, false) | (_, true, true) => out.extend(&pixel[..3]),
			(true, _, true) | (_, true, false) => out.extend(&pixel[1..]),
			_ => out.extend(pixel),
		}
	}
}

pub fn raw(out: &mut Vec<u8>, pixels: &[u32], format: PixelFormat) {
	out.extend(pixels.iter().flat_map(|p| format.pixel(*p)));
}

pub fn cursor(out: &mut Vec<u8>, cursor: &Cursor, format: PixelFormat) {
	raw(out, &cursor.pixels, format);
	for row in cursor.pixels.chunks(usize::from(cursor.width)) {
		for eight in row.chunks(8) {
			let mut bits = 0;
			for (i, pixel) in eight.iter().enumerate() {
				if pixel >> 24 >= 0x80 {
					bits |= 0x80 >> i;
				}
			}
			out.push(bits);
		}
	}
}

pub struct Encoder {
	zlib: Compress,
	tiles: Vec<u8>,
}

impl Encoder {
	pub fn new() -> Self {
		Self {
			zlib: Compress::new(Compression::fast(), true),
			tiles: Vec::new(),
		}
	}

	pub fn zrle(
		&mut self,
		out: &mut Vec<u8>,
		width: u16,
		pixels: &[u32],
		format: PixelFormat,
	) -> io::Result<()> {
		let width = usize::from(width);
		self.tiles.clear();
		let mut tile = Vec::with_capacity(TILE * TILE);
		for band in pixels.chunks(width * TILE) {
			for x in (0..width).step_by(TILE) {
				let tile_width = TILE.min(width - x);
				tile.clear();
				for row in band.chunks(width) {
					tile.extend(row[x..x + tile_width].iter().map(|p| p & 0xff_ffff));
				}
				encode_tile(&mut self.tiles, &tile, tile_width, format);
			}
		}

		let length_at = out.len();
		out.extend([0; 4]);
		self.deflate(out)?;
		let length = (out.len() - length_at - 4) as u32;
		out[length_at..length_at + 4].copy_from_slice(&length.to_be_bytes());
		Ok(())
	}

	fn deflate(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
		let mut input = self.tiles.as_slice();
		loop {
			out.reserve(input.len() / 2 + 256);
			let before = self.zlib.total_in();
			self.zlib
				.compress_vec(input, out, FlushCompress::Sync)
				.map_err(io::Error::other)?;
			input = &input[(self.zlib.total_in() - before) as usize..];
			if input.is_empty() && out.len() < out.capacity() {
				return Ok(());
			}
		}
	}
}

fn encode_tile(out: &mut Vec<u8>, tile: &[u32], width: usize, format: PixelFormat) {
	let Some(palette) = palette(tile) else {
		out.push(0);
		for pixel in tile {
			format.compact(out, *pixel);
		}
		return;
	};
	out.push(palette.len() as u8);
	for colour in &palette {
		format.compact(out, *colour);
	}
	let bits = match palette.len() {
		1 => return,
		2 => 1,
		3..=4 => 2,
		_ => 4,
	};
	for row in tile.chunks(width) {
		for group in row.chunks(8 / bits) {
			let mut byte = 0;
			for (i, pixel) in group.iter().enumerate() {
				let index = palette.iter().position(|c| c == pixel).unwrap_or_default();
				byte |= (index as u8) << (8 - bits * (i + 1));
			}
			out.push(byte);
		}
	}
}

fn palette(tile: &[u32]) -> Option<Vec<u32>> {
	let mut palette = Vec::with_capacity(MAX_PALETTE);
	let mut last = None;
	for pixel in tile {
		if last == Some(pixel) || palette.contains(pixel) {
			last = Some(pixel);
			continue;
		}
		if palette.len() == MAX_PALETTE {
			return None;
		}
		palette.push(*pixel);
		last = Some(pixel);
	}
	Some(palette)
}

#[cfg(test)]
mod tests {
	use flate2::{Decompress, FlushDecompress};

	use super::{Encoder, PixelFormat, encode_tile};

	#[test]
	fn few_colours_are_packed() {
		let mut out = Vec::new();
		encode_tile(&mut out, &[0x010203; 6], 3, PixelFormat::default());
		assert_eq!(out, [1, 3, 2, 1]);

		out.clear();
		encode_tile(&mut out, &[0, 1, 0, 1, 1, 1], 3, PixelFormat::default());
		assert_eq!(out, [2, 0, 0, 0, 1, 0, 0, 0b0100_0000, 0b1110_0000]);
	}

	#[test]
	fn one_stream_spans_all_rectangles() {
		let mut encoder = Encoder::new();
		let mut zlib = Decompress::new(true);
		let noise: Vec<u32> = (0..192 * 128u32)
			.map(|i| i.wrapping_mul(0x9e37_79b9) & 0xff_ffff)
			.collect();
		for _ in 0..3 {
			let mut out = Vec::new();
			encoder
				.zrle(&mut out, 192, &noise, PixelFormat::default())
				.expect("encoded");
			let length = u32::from_be_bytes([out[0], out[1], out[2], out[3]]) as usize;
			assert_eq!(length, out.len() - 4);
			let mut tiles = Vec::with_capacity(noise.len() * 4);
			zlib.decompress_vec(&out[4..], &mut tiles, FlushDecompress::Sync)
				.expect("decoded");
			assert_eq!(tiles.len(), noise.len() * 3 + 3 * 2);
		}
	}

	#[test]
	fn unsupported_formats_are_refused() {
		let wire = PixelFormat::default().to_wire();
		assert_eq!(PixelFormat::from_wire(&wire), Some(PixelFormat::default()));
		let mut palette = wire;
		palette[3] = 0;
		assert_eq!(PixelFormat::from_wire(&palette), None);
		let mut small = wire;
		small[0] = 16;
		assert_eq!(PixelFormat::from_wire(&small), None);
	}
}
