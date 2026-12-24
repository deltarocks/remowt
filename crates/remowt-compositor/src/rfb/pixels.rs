#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
	pub x: u16,
	pub y: u16,
	pub width: u16,
	pub height: u16,
}

impl Rect {
	pub fn all(size: (u16, u16)) -> Self {
		Self {
			x: 0,
			y: 0,
			width: size.0,
			height: size.1,
		}
	}

	pub fn clipped(at: (i32, i32), size: (i32, i32), limit: (u16, u16)) -> Option<Self> {
		let clip = |start: i32, len: i32, limit: u16| {
			let from = start.clamp(0, i32::from(limit));
			let to = start.saturating_add(len).clamp(from, i32::from(limit));
			(from as u16, (to - from) as u16)
		};
		let (x, width) = clip(at.0, size.0, limit.0);
		let (y, height) = clip(at.1, size.1, limit.1);
		(width > 0 && height > 0).then_some(Self {
			x,
			y,
			width,
			height,
		})
	}

	pub fn union(self, other: Self) -> Self {
		let x = self.x.min(other.x);
		let y = self.y.min(other.y);
		Self {
			x,
			y,
			width: (self.x + self.width).max(other.x + other.width) - x,
			height: (self.y + self.height).max(other.y + other.height) - y,
		}
	}

	pub fn copy(self, pixels: &[u32], stride: usize) -> Vec<u32> {
		let (x, width) = (usize::from(self.x), usize::from(self.width));
		let first = usize::from(self.y);
		(first..first + usize::from(self.height))
			.flat_map(|y| &pixels[y * stride + x..][..width])
			.copied()
			.collect()
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
	pub width: u16,
	pub height: u16,
	pub hotspot: (u16, u16),
	pub pixels: Vec<u32>,
}

const ARROW: [&str; 17] = [
	"#           ",
	"##          ",
	"#.#         ",
	"#..#        ",
	"#...#       ",
	"#....#      ",
	"#.....#     ",
	"#......#    ",
	"#.......#   ",
	"#........#  ",
	"#.....##### ",
	"#..#..#     ",
	"#.# #..#    ",
	"##  #..#    ",
	"#    #..#   ",
	"     #..#   ",
	"      ##    ",
];

impl Cursor {
	pub fn arrow() -> Self {
		Self {
			width: ARROW[0].len() as u16,
			height: ARROW.len() as u16,
			hotspot: (0, 0),
			pixels: ARROW
				.iter()
				.flat_map(|row| row.bytes())
				.map(|b| match b {
					b'#' => 0xff00_0000,
					b'.' => 0xffff_ffff,
					_ => 0,
				})
				.collect(),
		}
	}

	pub fn hidden() -> Self {
		Self {
			width: 1,
			height: 1,
			hotspot: (0, 0),
			pixels: vec![0],
		}
	}
}

#[cfg(test)]
mod tests {
	use super::Rect;

	#[test]
	fn damage_is_clipped_to_the_screen() {
		let rect = Rect::clipped((-5, 90), (20, 20), (100, 100));
		let expected = Rect {
			x: 0,
			y: 90,
			width: 15,
			height: 10,
		};
		assert_eq!(rect, Some(expected));
		assert_eq!(Rect::clipped((100, 0), (5, 5), (100, 100)), None);
		assert_eq!(Rect::clipped((0, 0), (-5, 5), (100, 100)), None);
	}

	#[test]
	fn a_copy_takes_the_rows_of_the_rectangle() {
		let pixels: Vec<u32> = (0..20).collect();
		let rect = Rect {
			x: 1,
			y: 2,
			width: 2,
			height: 2,
		};
		assert_eq!(rect.copy(&pixels, 5), [11, 12, 16, 17]);
	}
}
