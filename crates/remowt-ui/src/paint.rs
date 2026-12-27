use cosmic_text::{
	Attrs, Buffer, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, Metrics, Shaping,
	SwashCache, Weight, Wrap,
};

use crate::Error;

const LEFT_TO_RIGHT: char = '\u{200e}';

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
	pub width: f32,
	pub height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
	pub x: f32,
	pub y: f32,
	pub width: f32,
	pub height: f32,
}

impl Rect {
	pub fn contains(&self, x: f32, y: f32) -> bool {
		x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color(pub u32);

impl Color {
	fn channels(self) -> [u32; 4] {
		let v = self.0;
		[v >> 24, (v >> 16) & 0xff, (v >> 8) & 0xff, v & 0xff]
	}

	pub fn mix(self, other: Self, share: f32) -> Self {
		let (from, to) = (self.channels(), other.channels());
		let mixed = std::array::from_fn::<u32, 4, _>(|i| {
			(from[i] as f32 + (to[i] as f32 - from[i] as f32) * share).round() as u32
		});
		let [a, r, g, b] = mixed;
		Self((a << 24) | (r << 16) | (g << 8) | b)
	}

	pub(crate) fn premultiplied(self, coverage: u32) -> u32 {
		let [a, r, g, b] = self.channels();
		let a = a * coverage / 255;
		let mul = |c: u32| c * a / 255;
		(a << 24) | (mul(r) << 16) | (mul(g) << 8) | mul(b)
	}
}

#[derive(Debug, Clone, Copy)]
pub struct Style {
	pub size: f32,
	pub bold: bool,
	pub monospace: bool,
	pub color: Color,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overflow {
	Full,
	Wrap { lines: usize },
	KeepEnd,
}

pub struct Text {
	buffer: Buffer,
	color: Color,
	size: Size,
}

impl Text {
	pub fn size(&self) -> Size {
		self.size
	}
}

pub struct Fonts {
	system: FontSystem,
	glyphs: SwashCache,
}

impl Fonts {
	pub fn load() -> Result<Self, Error> {
		let mut system = FontSystem::new();
		if system.db_mut().is_empty() {
			return Err(Error::NoFonts);
		}
		Ok(Self {
			system,
			glyphs: SwashCache::new(),
		})
	}

	pub fn text(&mut self, text: &str, style: Style, width: f32, overflow: Overflow) -> Text {
		let mut buffer = Buffer::new(&mut self.system, Metrics::relative(style.size, 1.4));
		match overflow {
			Overflow::Full => buffer.set_wrap(Wrap::WordOrGlyph),
			Overflow::Wrap { lines } => {
				buffer.set_wrap(Wrap::WordOrGlyph);
				buffer.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(lines)));
			}
			Overflow::KeepEnd => {
				buffer.set_wrap(Wrap::None);
				buffer.set_ellipsize(Ellipsize::Start(EllipsizeHeightLimit::Lines(1)));
			}
		}
		buffer.set_size(Some(width), None);
		let attrs = Attrs::new()
			.family(if style.monospace {
				Family::Monospace
			} else {
				Family::SansSerif
			})
			.weight(if style.bold {
				Weight::BOLD
			} else {
				Weight::NORMAL
			});
		let text: String = text
			.split_inclusive('\n')
			.flat_map(|line| [LEFT_TO_RIGHT].into_iter().chain(line.chars()))
			.collect();
		buffer.set_text(&text, &attrs, Shaping::Advanced, None);
		buffer.shape_until_scroll(&mut self.system, false);
		let mut size = Size {
			width: 0.0,
			height: 0.0,
		};
		for run in buffer.layout_runs() {
			size.width = size.width.max(run.line_w);
			size.height = size.height.max(run.line_top + run.line_height);
		}
		Text {
			buffer,
			color: style.color,
			size,
		}
	}
}

pub struct Canvas {
	width: usize,
	height: usize,
	scale: f32,
	pixels: Vec<u32>,
	clip: [i32; 4],
}

impl Canvas {
	pub fn new(size: Size, scale: f32) -> Self {
		let width = ((size.width * scale).round() as usize).max(1);
		let height = ((size.height * scale).round() as usize).max(1);
		Self {
			width,
			height,
			scale,
			pixels: vec![0; width * height],
			clip: [0, 0, width as i32, height as i32],
		}
	}

	pub fn clip(&mut self, to: Option<Rect>) {
		let (width, height) = (self.width as i32, self.height as i32);
		self.clip = match to {
			Some(rect) => [
				((rect.x * self.scale).round() as i32).clamp(0, width),
				((rect.y * self.scale).round() as i32).clamp(0, height),
				(((rect.x + rect.width) * self.scale).round() as i32).clamp(0, width),
				(((rect.y + rect.height) * self.scale).round() as i32).clamp(0, height),
			],
			None => [0, 0, width, height],
		};
	}

	pub fn width(&self) -> usize {
		self.width
	}

	pub fn height(&self) -> usize {
		self.height
	}

	pub fn pixels(&self) -> &[u32] {
		&self.pixels
	}

	fn columns(&self, from: f32, to: f32) -> std::ops::Range<i32> {
		(from.floor() as i32).max(self.clip[0])..(to.ceil() as i32).min(self.clip[2])
	}

	fn rows(&self, from: f32, to: f32) -> std::ops::Range<i32> {
		(from.floor() as i32).max(self.clip[1])..(to.ceil() as i32).min(self.clip[3])
	}

	fn blend(&mut self, x: i32, y: i32, color: Color, coverage: u32) {
		let [left, top, right, bottom] = self.clip;
		if x < left || y < top || x >= right || y >= bottom {
			return;
		}
		let source = color.premultiplied(coverage);
		let left = 255 - (source >> 24);
		let pixel = &mut self.pixels[y as usize * self.width + x as usize];
		let mut out = 0;
		for shift in [0, 8, 16, 24] {
			let under = (*pixel >> shift) & 0xff;
			let over = (source >> shift) & 0xff;
			out |= (over + (under * left + 127) / 255).min(255) << shift;
		}
		*pixel = out;
	}

	pub fn fill(&mut self, rect: Rect, radius: f32, color: Color) {
		let s = self.scale;
		let (x0, y0) = (rect.x * s, rect.y * s);
		let (half_w, half_h) = (rect.width * s / 2.0, rect.height * s / 2.0);
		let (cx, cy) = (x0 + half_w, y0 + half_h);
		let radius = (radius * s).min(half_w).min(half_h);
		for y in self.rows(y0, y0 + half_h * 2.0) {
			for x in self.columns(x0, x0 + half_w * 2.0) {
				let dx = (x as f32 + 0.5 - cx).abs() - half_w + radius;
				let dy = (y as f32 + 0.5 - cy).abs() - half_h + radius;
				let distance = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
				let coverage = (0.5 - distance).clamp(0.0, 1.0);
				self.blend(x, y, color, (coverage * 255.0) as u32);
			}
		}
	}

	pub fn stroke(&mut self, rect: Rect, radius: f32, width: f32, color: Color) {
		let s = self.scale;
		let (x0, y0) = (rect.x * s, rect.y * s);
		let (half_w, half_h) = (rect.width * s / 2.0, rect.height * s / 2.0);
		let (cx, cy) = (x0 + half_w, y0 + half_h);
		let radius = (radius * s).min(half_w).min(half_h);
		let stroke_w = (width * s).max(1.0);
		for y in self.rows(y0, y0 + half_h * 2.0) {
			for x in self.columns(x0, x0 + half_w * 2.0) {
				let dx = (x as f32 + 0.5 - cx).abs() - half_w + radius;
				let dy = (y as f32 + 0.5 - cy).abs() - half_h + radius;
				let outer = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
				let inner = outer + stroke_w;
				let coverage = (0.5 - outer).clamp(0.0, 1.0) * (0.5 + inner).clamp(0.0, 1.0);
				if coverage > 0.0 {
					self.blend(x, y, color, (coverage * 255.0) as u32);
				}
			}
		}
	}

	pub fn text(&mut self, fonts: &mut Fonts, text: &Text, x: f32, y: f32) {
		let scale = self.scale;
		let [_, r, g, b] = text.color.channels();
		let color = cosmic_text::Color::rgb(r as u8, g as u8, b as u8);
		let [_, top, _, bottom] = self.clip;
		for run in text.buffer.layout_runs() {
			let run_top = (y + run.line_top - run.line_height) * scale;
			let run_bottom = (y + run.line_top + run.line_height * 2.0) * scale;
			if run_bottom < top as f32 || run_top > bottom as f32 {
				continue;
			}
			for glyph in run.glyphs {
				let physical = glyph.physical((x * scale, (y + run.line_y) * scale), scale);
				fonts.glyphs.with_pixels(
					&mut fonts.system,
					physical.cache_key,
					color,
					|dx, dy, c| {
						let opaque = Color(
							0xff00_0000
								| u32::from(c.r()) << 16 | u32::from(c.g()) << 8
								| u32::from(c.b()),
						);
						self.blend(physical.x + dx, physical.y + dy, opaque, u32::from(c.a()));
					},
				);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{Canvas, Color, Rect, Size};

	const SIZE: Size = Size {
		width: 10.0,
		height: 10.0,
	};

	#[test]
	fn a_fill_covers_its_rectangle_at_any_scale() {
		for scale in [1.0, 1.25, 2.0] {
			let mut canvas = Canvas::new(SIZE, scale);
			let all = Rect {
				x: 0.0,
				y: 0.0,
				width: 10.0,
				height: 10.0,
			};
			canvas.fill(all, 0.0, Color(0xff10_2030));
			let middle =
				canvas.pixels()[canvas.width() * (canvas.height() / 2) + canvas.width() / 2];
			assert_eq!(middle, 0xff10_2030);
			assert_eq!(canvas.width(), (10.0_f32 * scale).round() as usize);
		}
	}

	#[test]
	fn drawing_outside_the_canvas_is_clipped() {
		let mut canvas = Canvas::new(SIZE, 1.0);
		let outside = Rect {
			x: -5.0,
			y: 8.0,
			width: 30.0,
			height: 30.0,
		};
		canvas.fill(outside, 0.0, Color(0xffff_ffff));
		assert_eq!(canvas.pixels()[0], 0);
		assert_eq!(canvas.pixels()[95], 0xffff_ffff);
	}

	#[test]
	fn a_stroke_draws_only_the_perimeter() {
		let mut canvas = Canvas::new(SIZE, 1.0);
		let all = Rect {
			x: 0.0,
			y: 0.0,
			width: 10.0,
			height: 10.0,
		};
		canvas.stroke(all, 0.0, 1.0, Color(0xffff_0000));
		assert_eq!(canvas.pixels()[0], 0xffff_0000);
		assert_eq!(canvas.pixels()[55], 0);
	}
}
