use std::time::{Duration, Instant};

use remowt_ui::motion::Transition;
use remowt_ui::paint::{Canvas, Color, Fonts, Overflow, Rect, Size, Style, Text};
use remowt_ui::{App, Flow, Input, Span};
use tokio::sync::oneshot;

use crate::Prompt;

// delta-docs dark palette (packages/chrome/colors.css)
const BG_0: Color = Color(0xff1a_1a1a);
const BG_1: Color = Color(0xff1f_1f1f);
const BG_2: Color = Color(0xff2f_2f2f);
const BG_3: Color = Color(0xff3f_3f3f);

const FG_0: Color = Color(0xffe6_e6f4);
const FG_1: Color = Color(0xffc8_c8d2);
const FG_2: Color = Color(0xff9a_9aa4);
const FG_3: Color = Color(0xff6f_6f78);
const FG_ON_ACCENT: Color = Color(0xff1a_1a1a);

const ACCENT: Color = Color(0xfff7_6707);
const ACCENT_BRIGHT: Color = Color(0xffff_922b);
const ACCENT_HOVER: Color = Color(0xffff_c078);
const ACCENT_RED: Color = Color(0xfffb_4934);
const ERROR_TINT: Color = Color(0xff35_2321);

const WIDTH: f32 = 480.0;
const OUTER_RADIUS: f32 = 6.0;
const PAD_X: f32 = 22.0;
const PAD_Y: f32 = 18.0;
const GAP: f32 = 14.0;
const HEADER_PAD_Y: f32 = 9.0;
const LABEL_WIDTH: f32 = 104.0;
const ROW_PAD_X: f32 = 12.0;
const ROW_PAD_Y: f32 = 8.0;
const ROW_GAP: f32 = 2.0;
const DETAIL_PAD_X: f32 = 12.0;
const DETAIL_PAD_Y: f32 = 7.0;
const BTN_PAD_X: f32 = 13.0;
const BTN_PAD_Y: f32 = 6.0;
const BTN_GAP: f32 = 8.0;

const ROWS: [usize; 4] = [8, 4, 2, 1];
const MAX_CHARS: usize = 100_000;
const MIN_VIEW: f32 = 60.0;
const WHEEL: f32 = 3.0;
const BAR_WIDTH: f32 = 3.0;

const TITLE_STYLE: Style = Style {
	size: 17.0,
	bold: true,
	monospace: false,
	color: FG_0,
};
const BODY_STYLE: Style = Style {
	size: 14.0,
	bold: false,
	monospace: false,
	color: FG_1,
};
const CHOICE_STYLE: Style = Style {
	size: 14.0,
	bold: false,
	monospace: false,
	color: FG_1,
};
const CHOICE_ACTIVE_STYLE: Style = Style {
	size: 14.0,
	bold: true,
	monospace: false,
	color: FG_0,
};
const INPUT_STYLE: Style = Style {
	size: 14.0,
	bold: false,
	monospace: false,
	color: FG_0,
};
const SOURCE_STYLE: Style = Style {
	size: 12.0,
	bold: false,
	monospace: true,
	color: FG_2,
};
const DETAIL_LABEL_STYLE: Style = Style {
	size: 12.5,
	bold: false,
	monospace: false,
	color: FG_2,
};
const DETAIL_VALUE_STYLE: Style = Style {
	size: 12.5,
	bold: false,
	monospace: true,
	color: FG_0,
};
const HINT_STYLE: Style = Style {
	size: 12.0,
	bold: false,
	monospace: false,
	color: FG_3,
};
const KBD_SIZE: f32 = 11.0;
const LABEL_STYLE: Style = Style {
	color: FG_2,
	..INPUT_STYLE
};

// delta-docs .dd-input-field (packages/chrome/forms.css)
const FIELD_MOTION: Duration = Duration::from_millis(250);
const LABEL_MARGIN: f32 = 1.6;
const LABEL_SCALE: f32 = 0.7;
const LABEL_RISE: f32 = 1.2;

const fn with_alpha(color: Color, alpha: u8) -> Color {
	Color((color.0 & 0x00ff_ffff) | ((alpha as u32) << 24))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Question {
	Choice(Vec<String>),
	Text { echo: bool },
	Message { error: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
	Chosen(u32),
	Entered(String),
	Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
	Choice(usize),
	Accept,
	Cancel,
	More,
}

#[derive(Clone, Copy)]
enum ButtonKind {
	Secondary,
	Primary,
	Danger,
}

struct Button<'a> {
	label: &'a str,
	key: &'a str,
	kind: ButtonKind,
	hit: Hit,
}

const MORE: Button<'static> = Button {
	label: "More",
	key: "PgDn",
	kind: ButtonKind::Secondary,
	hit: Hit::More,
};

#[derive(Clone, Copy)]
enum Shape {
	Fill {
		rect: Rect,
		radius: f32,
		color: Color,
	},
	Stroke {
		rect: Rect,
		radius: f32,
		width: f32,
		color: Color,
	},
}

impl Shape {
	fn draw(self, canvas: &mut Canvas, dy: f32) {
		let moved = |rect: Rect| Rect {
			y: rect.y + dy,
			..rect
		};
		match self {
			Shape::Fill {
				rect,
				radius,
				color,
			} => canvas.fill(moved(rect), radius, color),
			Shape::Stroke {
				rect,
				radius,
				width,
				color,
			} => canvas.stroke(moved(rect), radius, width, color),
		}
	}
}

struct Body {
	width: f32,
	height: f32,
	shapes: Vec<Shape>,
	texts: Vec<(Text, f32, f32)>,
}

pub(crate) struct Dialog {
	title: String,
	source: String,
	message: String,
	details: Vec<(String, String)>,
	question: Question,
	selected: usize,
	hovered: Option<Hit>,
	entered: String,
	focused: bool,
	pub(crate) still: bool,
	label: Transition,
	border: Transition,
	now: Instant,
	answer: Option<oneshot::Sender<Answer>>,

	size: Size,
	body: Option<Body>,
	view: Rect,
	content: u64,
	offset: f32,
	read: f32,
	shapes: Vec<Shape>,
	texts: Vec<(Text, f32, f32)>,
	hits: Vec<(Rect, Hit)>,
}

fn changes_direction(c: char) -> bool {
	matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn clean(text: &str, keep_lines: bool) -> String {
	let out: String = text
		.chars()
		.map(|c| match c {
			'\n' | '\u{2028}' | '\u{2029}' if keep_lines => '\n',
			'\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => ' ',
			c if c.is_control() || changes_direction(c) => char::REPLACEMENT_CHARACTER,
			c => c,
		})
		.collect();
	out.trim().to_owned()
}

/// A prompt that is shown is shown whole, so one that is too long isn't asked at all.
pub(crate) fn too_long(prompt: &Prompt, question: &Question) -> Option<String> {
	let texts = [&prompt.title, &prompt.message].into_iter();
	let details = prompt.details.iter().flat_map(|d| [&d.label, &d.value]);
	let variants = match question {
		Question::Choice(variants) => variants.as_slice(),
		_ => &[],
	};
	let length: usize = texts
		.chain(details)
		.chain(variants)
		.map(String::as_str)
		.chain(prompt.source.iter().map(|source| &*source.0))
		.map(|text| text.chars().count() + 1)
		.sum();
	(length > MAX_CHARS).then(|| {
		format!("the prompt has {length} characters, and more than {MAX_CHARS} are not shown")
	})
}

impl Dialog {
	pub(crate) fn new(
		prompt: &Prompt,
		question: Question,
		answer: oneshot::Sender<Answer>,
	) -> Self {
		let source_parts: Vec<String> = prompt
			.source
			.iter()
			.map(|s| clean(&s.0, false))
			.filter(|s| !s.is_empty())
			.collect();
		let details: Vec<(String, String)> = prompt
			.details
			.iter()
			.map(|d| (clean(&d.label, false), clean(&d.value, false)))
			.collect();
		let title = clean(&prompt.title, false);
		let question = match question {
			Question::Choice(variants) => {
				Question::Choice(variants.iter().map(|v| clean(v, false)).collect())
			}
			question => question,
		};
		Self {
			title: title.strip_suffix(':').unwrap_or(&title).to_owned(),
			source: source_parts.join("  \u{203a}  "),
			message: clean(&prompt.message, true),
			details,
			question,
			selected: 0,
			hovered: None,
			entered: String::new(),
			focused: false,
			still: false,
			label: Transition::new(FIELD_MOTION),
			border: Transition::new(FIELD_MOTION),
			now: Instant::now(),
			answer: Some(answer),
			size: Size {
				width: 0.0,
				height: 0.0,
			},
			body: None,
			view: Rect {
				x: 0.0,
				y: 0.0,
				width: 0.0,
				height: 0.0,
			},
			content: 0,
			offset: 0.0,
			read: 0.0,
			shapes: Vec::new(),
			texts: Vec::new(),
			hits: Vec::new(),
		}
	}

	fn choices(&self) -> usize {
		match &self.question {
			Question::Choice(variants) => variants.len(),
			_ => 0,
		}
	}

	fn is_error(&self) -> bool {
		matches!(self.question, Question::Message { error: true })
	}

	fn motion(&self, transition: Transition, on: bool) -> f32 {
		if self.still {
			f32::from(u8::from(on))
		} else {
			transition.value(self.now)
		}
	}

	fn floats(&self) -> bool {
		self.focused || !self.entered.is_empty()
	}

	fn title_in_field(&self, fonts: &mut Fonts, width: f32) -> bool {
		if !matches!(self.question, Question::Text { .. }) || self.title.is_empty() {
			return false;
		}
		let lines = Overflow::Wrap { lines: 2 };
		let one = fonts.text(" ", LABEL_STYLE, width, lines).size().height;
		fonts
			.text(&self.title, LABEL_STYLE, width, lines)
			.size()
			.height <= one
	}

	fn finish(&mut self, answer: Option<Answer>) -> Flow {
		let sender = self.answer.take();
		if let (Some(sender), Some(answer)) = (sender, answer) {
			let _ = sender.send(answer);
		}
		Flow::Done
	}

	fn overflows(&self) -> bool {
		self.body
			.as_ref()
			.is_some_and(|body| body.height > self.view.height + 0.5)
	}

	fn unread(&self) -> bool {
		self.body
			.as_ref()
			.is_none_or(|body| self.read + 0.5 < body.height)
	}

	fn scroll(&mut self, by: f32) -> Flow {
		let Some(body) = &self.body else {
			return Flow::Idle;
		};
		let last = (body.height - self.view.height).max(0.0).min(self.read);
		let offset = (self.offset + by).clamp(0.0, last);
		if offset == self.offset {
			return Flow::Idle;
		}
		self.offset = offset;
		Flow::Redraw
	}

	fn page(&self) -> f32 {
		(self.view.height - BODY_STYLE.size * 1.4).max(BODY_STYLE.size)
	}

	fn accept(&mut self) -> Flow {
		if self.unread() && !matches!(self.question, Question::Message { .. }) {
			return Flow::Idle;
		}
		let answer = match &self.question {
			Question::Choice(variants) if variants.is_empty() => None,
			Question::Choice(_) => Some(Answer::Chosen(self.selected as u32)),
			Question::Text { .. } => Some(Answer::Entered(std::mem::take(&mut self.entered))),
			Question::Message { .. } => Some(Answer::Closed),
		};
		self.finish(answer)
	}

	fn select(&mut self, step: isize) -> Flow {
		let count = self.choices() as isize;
		if count == 0 {
			return Flow::Idle;
		}
		self.selected = (self.selected as isize + step).rem_euclid(count) as usize;
		Flow::Redraw
	}

	fn hit_at(&self, x: f32, y: f32) -> Option<Hit> {
		self.hits
			.iter()
			.find(|(rect, _)| rect.contains(x, y))
			.map(|(_, hit)| *hit)
	}

	fn fill(&mut self, rect: Rect, radius: f32, color: Color) {
		self.shapes.push(Shape::Fill {
			rect,
			radius,
			color,
		});
	}

	fn stroke(&mut self, rect: Rect, radius: f32, width: f32, color: Color) {
		self.shapes.push(Shape::Stroke {
			rect,
			radius,
			width,
			color,
		});
	}

	fn place(&mut self, text: Text, x: f32, y: f32) -> f32 {
		let height = text.size().height;
		self.texts.push((text, x, y));
		height
	}

	/// Render a `.dd-chord kbd` keycap at `(x, y)` and return its `(width, height)`.
	fn measure_kbd(fonts: &mut Fonts, label: &str, color: Color) -> (Text, Size) {
		let style = Style {
			size: KBD_SIZE,
			bold: false,
			monospace: true,
			color,
		};
		let text = fonts.text(label, style, 120.0, Overflow::Wrap { lines: 1 });
		let ts = text.size();
		let size = Size {
			width: (ts.width + 9.0).max(19.0),
			height: ts.height + 2.0,
		};
		(text, size)
	}

	fn place_kbd(&mut self, text: Text, size: Size, x: f32, y: f32, color: Color) {
		let ts = text.size();
		let rect = Rect {
			x,
			y,
			width: size.width,
			height: size.height,
		};
		self.fill(rect, 3.0, with_alpha(color, 0x18));
		self.stroke(rect, 3.0, 1.0, with_alpha(color, 0x66));
		// Extra 1px bottom border thickness (`.dd-chord kbd { border-bottom-width: 2px; }`)
		self.fill(
			Rect {
				x: x + 1.5,
				y: y + size.height - 2.0,
				width: (size.width - 3.0).max(0.0),
				height: 1.0,
			},
			0.0,
			with_alpha(color, 0x66),
		);
		let tx = x + (size.width - ts.width) / 2.0;
		let ty = y + (size.height - ts.height) / 2.0 - 0.5;
		self.place(text, tx, ty);
	}

	/// Measure and place a sharp `.dd-forms` button with a trailing `.dd-chord` keycap.
	fn layout_button(
		&mut self,
		fonts: &mut Fonts,
		button: Button<'_>,
		right_edge: f32,
		y: f32,
	) -> (f32, f32) {
		let hovered = self.hovered == Some(button.hit);
		let (bg, border, fg, kbd_color, bold) = match button.kind {
			ButtonKind::Secondary => (
				BG_2,
				if hovered { FG_2 } else { BG_3 },
				if hovered { FG_0 } else { FG_1 },
				FG_2,
				false,
			),
			ButtonKind::Primary => (
				ACCENT,
				if hovered { ACCENT_HOVER } else { ACCENT },
				FG_ON_ACCENT,
				FG_ON_ACCENT,
				true,
			),
			ButtonKind::Danger => (
				ACCENT_RED,
				if hovered { FG_0 } else { ACCENT_RED },
				FG_ON_ACCENT,
				FG_ON_ACCENT,
				true,
			),
		};

		let label_style = Style {
			size: 13.0,
			bold,
			monospace: false,
			color: fg,
		};
		let label_text = fonts.text(
			button.label,
			label_style,
			200.0,
			Overflow::Wrap { lines: 1 },
		);
		let ls = label_text.size();
		let (kbd_text, kbd_size) = Self::measure_kbd(fonts, button.key, kbd_color);
		let kbd_gap = 7.0;

		let content_h = ls.height.max(kbd_size.height);
		let width = BTN_PAD_X * 2.0 + ls.width + kbd_gap + kbd_size.width;
		let height = BTN_PAD_Y * 2.0 + content_h;
		let x = right_edge - width;
		let rect = Rect {
			x,
			y,
			width,
			height,
		};

		self.fill(rect, 0.0, bg);
		self.stroke(rect, 0.0, 1.0, border);
		self.hits.push((rect, button.hit));

		self.place(label_text, x + BTN_PAD_X, y + (height - ls.height) / 2.0);
		self.place_kbd(
			kbd_text,
			kbd_size,
			x + BTN_PAD_X + ls.width + kbd_gap,
			y + (height - kbd_size.height) / 2.0,
			kbd_color,
		);

		(x, height)
	}

	fn arrange_body(&mut self, fonts: &mut Fonts, width: f32) {
		if self.body.as_ref().is_some_and(|body| body.width == width) {
			return;
		}
		self.shapes.clear();
		self.texts.clear();
		let inner = width - PAD_X * 2.0;
		let input_inner = (inner - ROW_PAD_X * 2.0 - 4.0).max(20.0);
		let labelled = self.title_in_field(fonts, input_inner);
		let mut y = PAD_Y;

		// Heading (.dd-modal .heading)
		if !self.title.is_empty() && !labelled {
			let title_style = Style {
				color: if self.is_error() { ACCENT_RED } else { FG_0 },
				..TITLE_STYLE
			};
			let text = fonts.text(&self.title, title_style, inner, Overflow::Full);
			let after = if !self.message.is_empty() && !self.is_error() {
				6.0
			} else {
				GAP
			};
			y += self.place(text, PAD_X, y) + after;
		}

		// Message body (with .form-error callout box on error messages)
		if !self.message.is_empty() {
			let overflow = Overflow::Full;
			if self.is_error() {
				let style = Style {
					color: ACCENT_RED,
					..BODY_STYLE
				};
				let callout_pad_x = 14.0;
				let callout_pad_y = 11.0;
				let text = fonts.text(&self.message, style, inner - callout_pad_x * 2.0, overflow);
				let rect = Rect {
					x: PAD_X,
					y,
					width: inner,
					height: text.size().height + callout_pad_y * 2.0,
				};
				self.fill(rect, 0.0, ERROR_TINT);
				self.stroke(rect, 0.0, 1.0, ACCENT_RED);
				self.place(text, PAD_X + callout_pad_x, y + callout_pad_y);
				y += rect.height + GAP;
			} else {
				let text = fonts.text(&self.message, BODY_STYLE, inner, overflow);
				y += self.place(text, PAD_X, y) + GAP;
			}
		}

		// Details table (.dd-list-table inside a recessed BG_0 panel)
		if !self.details.is_empty() {
			let table_top = y;
			let table_shape_idx = self.shapes.len();
			// Placeholder filled once we know total height
			self.fill(
				Rect {
					x: PAD_X,
					y: table_top,
					width: inner,
					height: 0.0,
				},
				0.0,
				BG_0,
			);
			let details = self.details.clone();
			let count = details.len();
			let value_x = PAD_X + DETAIL_PAD_X + LABEL_WIDTH;
			let value_w = (inner - DETAIL_PAD_X * 2.0 - LABEL_WIDTH).max(40.0);
			let label_w = (LABEL_WIDTH - 10.0).max(20.0);

			for (i, (label, value)) in details.into_iter().enumerate() {
				let lines = Overflow::Full;
				let row_y = y + DETAIL_PAD_Y;
				let row_h = if label.is_empty() {
					let val = fonts.text(&value, HINT_STYLE, inner - DETAIL_PAD_X * 2.0, lines);
					self.place(val, PAD_X + DETAIL_PAD_X, row_y)
				} else {
					let lbl = fonts.text(&label, DETAIL_LABEL_STYLE, label_w, lines);
					let val = fonts.text(&value, DETAIL_VALUE_STYLE, value_w, lines);
					let lh = self.place(lbl, PAD_X + DETAIL_PAD_X, row_y);
					let vh = self.place(val, value_x, row_y);
					lh.max(vh)
				};
				y += DETAIL_PAD_Y * 2.0 + row_h;
				if i + 1 < count {
					self.fill(
						Rect {
							x: PAD_X + 1.0,
							y,
							width: inner - 2.0,
							height: 1.0,
						},
						0.0,
						BG_2,
					);
					y += 1.0;
				}
			}

			let table_rect = Rect {
				x: PAD_X,
				y: table_top,
				width: inner,
				height: y - table_top,
			};
			self.shapes[table_shape_idx] = Shape::Fill {
				rect: table_rect,
				radius: 0.0,
				color: BG_0,
			};
			self.stroke(table_rect, 0.0, 1.0, BG_2);
			y += GAP;
		}
		self.content += 1;
		self.offset = 0.0;
		self.read = 0.0;
		self.body = Some(Body {
			width,
			height: y,
			shapes: std::mem::take(&mut self.shapes),
			texts: std::mem::take(&mut self.texts),
		});
	}

	fn arrange(&mut self, fonts: &mut Fonts, width: f32, rows: usize, cut: f32) -> f32 {
		self.shapes.clear();
		self.texts.clear();
		self.hits.clear();

		let inner = width - PAD_X * 2.0;
		let input_inner = (inner - ROW_PAD_X * 2.0 - 4.0).max(20.0);
		let labelled = self.title_in_field(fonts, input_inner);

		// Top provenance strip (recessed BG_0 band like .dd-header)
		let mut y = if !self.source.is_empty() {
			let badge_w = 3.0;
			let badge_gap = 9.0;
			let text = fonts.text(
				&self.source,
				SOURCE_STYLE,
				inner - badge_w - badge_gap,
				Overflow::Full,
			);
			let th = text.size().height;
			let strip_h = HEADER_PAD_Y * 2.0 + th;

			// Rounded top band inside outer border, squared off at the bottom
			self.fill(
				Rect {
					x: 1.0,
					y: 1.0,
					width: width - 2.0,
					height: strip_h - 1.0,
				},
				OUTER_RADIUS - 1.0,
				BG_0,
			);
			self.fill(
				Rect {
					x: 1.0,
					y: (strip_h - OUTER_RADIUS).max(1.0),
					width: width - 2.0,
					height: OUTER_RADIUS.min(strip_h - 1.0),
				},
				0.0,
				BG_0,
			);
			// Accent tick on the provenance strip
			let tick_color = if self.is_error() { ACCENT_RED } else { ACCENT };
			self.fill(
				Rect {
					x: PAD_X,
					y: HEADER_PAD_Y + 2.0,
					width: badge_w,
					height: (th - 4.0).max(6.0),
				},
				1.5,
				tick_color,
			);
			self.place(text, PAD_X + badge_w + badge_gap, HEADER_PAD_Y);
			// Bottom hairline separator
			self.fill(
				Rect {
					x: 1.0,
					y: strip_h,
					width: width - 2.0,
					height: 1.0,
				},
				0.0,
				BG_2,
			);
			strip_h + 1.0
		} else {
			1.0
		};

		let whole = self.body.as_ref().map_or(0.0, |body| body.height);
		self.view = Rect {
			x: 1.0,
			y,
			width: width - 2.0,
			height: whole - cut,
		};
		y += self.view.height;
		if self.overflows() {
			let line = Rect {
				height: 1.0,
				y,
				..self.view
			};
			self.fill(line, 0.0, BG_3);
			y += 1.0 + GAP;
		}

		// Interactive control + footer actions
		let mut left_hint: Option<(&str, String)> = None;
		match self.question.clone() {
			Question::Choice(variants) => {
				let total = variants.len();
				let first = self
					.selected
					.saturating_sub(rows / 2)
					.min(total.saturating_sub(rows));
				let check_w = 18.0;
				let text_w = (inner - ROW_PAD_X * 2.0 - check_w).max(40.0);

				for (index, variant) in variants.iter().enumerate().skip(first).take(rows) {
					let selected = index == self.selected;
					let style = if selected {
						CHOICE_ACTIVE_STYLE
					} else {
						CHOICE_STYLE
					};
					let text = fonts.text(variant, style, text_w, Overflow::Full);
					let th = text.size().height;
					let rect = Rect {
						x: PAD_X,
						y,
						width: inner,
						height: th + ROW_PAD_Y * 2.0,
					};
					if selected {
						self.fill(rect, 0.0, BG_2);
						self.stroke(rect, 0.0, 1.0, BG_3);
						// Crisp left orange accent bar
						self.fill(
							Rect {
								x: rect.x,
								y: rect.y,
								width: 2.5,
								height: rect.height,
							},
							0.0,
							ACCENT,
						);
						let check = fonts.text(
							"\u{2713}",
							Style {
								size: 13.0,
								bold: true,
								monospace: false,
								color: ACCENT_BRIGHT,
							},
							check_w,
							Overflow::Wrap { lines: 1 },
						);
						let cs = check.size();
						self.place(
							check,
							rect.x + rect.width - ROW_PAD_X - cs.width,
							rect.y + (rect.height - cs.height) / 2.0,
						);
					}
					self.hits.push((rect, Hit::Choice(index)));
					self.place(text, PAD_X + ROW_PAD_X, y + ROW_PAD_Y);
					y += rect.height + ROW_GAP;
				}
				if total > 0 {
					y -= ROW_GAP;
				}
				let hint_label = if total > rows {
					format!("select  \u{00b7}  {}/{total}", self.selected + 1)
				} else {
					"select".to_owned()
				};
				left_hint = Some(("\u{2191}\u{2193}", hint_label));
			}
			Question::Text { echo } => {
				let shown = if echo {
					clean(&self.entered, false)
				} else {
					"\u{2022}".repeat(self.entered.chars().count())
				};
				let line = if shown.is_empty() { " " } else { &shown };
				let style = Style {
					monospace: !echo,
					..INPUT_STYLE
				};
				let text = fonts.text(line, style, input_inner, Overflow::KeepEnd);
				let Size {
					width: text_width,
					height,
				} = text.size();
				if labelled {
					y += LABEL_STYLE.size * LABEL_MARGIN - GAP;
				}
				let field = Rect {
					x: PAD_X,
					y,
					width: inner,
					height: height + ROW_PAD_Y * 2.0,
				};
				self.fill(field, 0.0, BG_0);
				let border = self.motion(self.border, self.focused);
				self.stroke(field, 0.0, 1.0, BG_3.mix(ACCENT_BRIGHT, border));
				let end = if shown.is_empty() {
					0.0
				} else {
					text_width.min(input_inner)
				};
				let caret = Rect {
					x: PAD_X + ROW_PAD_X + end + 1.0,
					y: y + ROW_PAD_Y + 1.5,
					width: 2.0,
					height: (height - 3.0).max(8.0),
				};
				if self.focused {
					self.fill(caret, 0.0, ACCENT_BRIGHT);
				}
				self.place(text, PAD_X + ROW_PAD_X, y + ROW_PAD_Y);
				if labelled {
					let raised = self.motion(self.label, self.floats());
					let between = |from: f32, to: f32| from + (to - from) * raised;
					let size = LABEL_STYLE.size * between(1.0, LABEL_SCALE);
					let style = Style {
						size,
						..LABEL_STYLE
					};
					let lines = Overflow::Wrap { lines: 1 };
					let label = fonts.text(&self.title, style, inner, lines);
					let up = -LABEL_RISE * LABEL_STYLE.size * LABEL_SCALE;
					let (x, top) = (between(ROW_PAD_X, 0.0), between(ROW_PAD_Y, up));
					self.place(label, PAD_X + x, y + top);
				}
				y += field.height;
				left_hint = Some(("^U", "clear".to_owned()));
			}
			Question::Message { .. } => {}
		}

		// Footer action bar (.dd-modal .actions)
		if !matches!(self.question, Question::Message { .. }) {
			y += GAP;
			self.fill(
				Rect {
					x: PAD_X,
					y,
					width: inner,
					height: 1.0,
				},
				0.0,
				BG_2,
			);
			y += 13.0;
		} else {
			y += 2.0;
		}

		let more = self.overflows() && self.unread();
		if more {
			left_hint = Some(("PgDn", "scroll to the end first".to_owned()));
		}

		let right_edge = PAD_X + inner;
		let footer_h = match self.question {
			Question::Choice(_) => {
				let (accept_x, h1) = self.layout_button(
					fonts,
					if more {
						MORE
					} else {
						Button {
							label: "Confirm",
							key: "\u{21b5}",
							kind: ButtonKind::Primary,
							hit: Hit::Accept,
						}
					},
					right_edge,
					y,
				);
				let (_, h2) = self.layout_button(
					fonts,
					Button {
						label: "Cancel",
						key: "Esc",
						kind: ButtonKind::Secondary,
						hit: Hit::Cancel,
					},
					accept_x - BTN_GAP,
					y,
				);
				h1.max(h2)
			}
			Question::Text { .. } => {
				let (accept_x, h1) = self.layout_button(
					fonts,
					if more {
						MORE
					} else {
						Button {
							label: "OK",
							key: "\u{21b5}",
							kind: ButtonKind::Primary,
							hit: Hit::Accept,
						}
					},
					right_edge,
					y,
				);
				let (_, h2) = self.layout_button(
					fonts,
					Button {
						label: "Cancel",
						key: "Esc",
						kind: ButtonKind::Secondary,
						hit: Hit::Cancel,
					},
					accept_x - BTN_GAP,
					y,
				);
				h1.max(h2)
			}
			Question::Message { error } => {
				let kind = if error {
					ButtonKind::Danger
				} else {
					ButtonKind::Primary
				};
				let (_, h) = self.layout_button(
					fonts,
					Button {
						label: "Close",
						key: "\u{21b5}",
						kind,
						hit: Hit::Accept,
					},
					right_edge,
					y,
				);
				h
			}
		};

		if let Some((key, label)) = left_hint {
			let (kbd_text, kbd_size) = Self::measure_kbd(fonts, key, FG_2);
			let label_text = fonts.text(&label, HINT_STYLE, 180.0, Overflow::Wrap { lines: 1 });
			let ls = label_text.size();
			self.place_kbd(
				kbd_text,
				kbd_size,
				PAD_X,
				y + (footer_h - kbd_size.height) / 2.0,
				FG_2,
			);
			self.place(
				label_text,
				PAD_X + kbd_size.width + 6.0,
				y + (footer_h - ls.height) / 2.0,
			);
		}

		y + footer_h + PAD_Y
	}
}

impl App for Dialog {
	fn layout(&mut self, fonts: &mut Fonts, max: Size) -> Option<Size> {
		self.now = Instant::now();
		self.label.turn(self.floats(), self.now);
		self.border.turn(self.focused, self.now);
		let width = WIDTH.min(max.width);
		self.arrange_body(fonts, width);
		let whole = self.body.as_ref()?.height;
		for rows in ROWS {
			let mut height = self.arrange(fonts, width, rows, 0.0);
			if height > max.height {
				let cut = height + 1.0 + GAP - max.height;
				if whole - cut < MIN_VIEW {
					continue;
				}
				height = self.arrange(fonts, width, rows, cut);
			}
			self.offset = self.offset.min((whole - self.view.height).max(0.0));
			self.size = Size { width, height };
			return Some(self.size);
		}
		None
	}

	fn draw(&self, fonts: &mut Fonts, canvas: &mut Canvas) {
		let outer = Rect {
			x: 0.0,
			y: 0.0,
			width: self.size.width,
			height: self.size.height,
		};
		canvas.fill(outer, OUTER_RADIUS, BG_1);
		if let Some(body) = &self.body {
			canvas.clip(Some(self.view));
			let dy = self.view.y - self.offset;
			for shape in &body.shapes {
				shape.draw(canvas, dy);
			}
			for (text, x, y) in &body.texts {
				canvas.text(fonts, text, *x, y + dy);
			}
			if self.overflows() {
				let share = |length: f32| length / body.height * self.view.height;
				let bar = Rect {
					x: self.view.x + self.view.width - BAR_WIDTH * 2.0,
					y: self.view.y + share(self.offset),
					width: BAR_WIDTH,
					height: share(self.view.height).max(BAR_WIDTH * 4.0),
				};
				canvas.fill(bar, BAR_WIDTH / 2.0, FG_3);
			}
			canvas.clip(None);
		}
		for shape in &self.shapes {
			shape.draw(canvas, 0.0);
		}
		for (text, x, y) in &self.texts {
			canvas.text(fonts, text, *x, *y);
		}
		// Outer modal border drawn last so top header strip stays cleanly framed
		canvas.stroke(outer, OUTER_RADIUS, 1.0, BG_3);
	}

	fn animating(&self) -> bool {
		!self.still && (self.label.runs(self.now) || self.border.runs(self.now))
	}

	fn span(&self) -> Span {
		Span {
			content: self.content,
			top: self.offset,
			bottom: self.offset + self.view.height,
		}
	}

	fn presented(&mut self, span: Span) -> Flow {
		let unread = self.unread();
		if span.content == self.content && span.top <= self.read {
			self.read = self.read.max(span.bottom);
		}
		if unread != self.unread() && self.overflows() {
			Flow::Redraw
		} else {
			Flow::Idle
		}
	}

	fn input(&mut self, input: Input) -> Flow {
		match input {
			Input::Focused(focused) => {
				self.focused = focused;
				Flow::Redraw
			}
			Input::Enter => self.accept(),
			Input::Escape => match self.question {
				Question::Message { .. } => self.accept(),
				_ => self.finish(None),
			},
			Input::PageUp => self.scroll(-self.page()),
			Input::PageDown => self.scroll(self.page()),
			Input::Scrolled(by) => self.scroll(by * WHEEL),
			Input::Up | Input::Previous => self.select(-1),
			Input::Down | Input::Next => self.select(1),
			Input::Clicked { x, y } => match self.hit_at(x, y) {
				Some(Hit::Choice(index)) => {
					self.selected = index;
					match self.accept() {
						Flow::Idle => Flow::Redraw,
						flow => flow,
					}
				}
				Some(Hit::More) => self.scroll(self.page()),
				Some(Hit::Accept) => self.accept(),
				Some(Hit::Cancel) => self.finish(None),
				None => Flow::Idle,
			},
			Input::PointerMoved { x, y } => {
				let hit = self.hit_at(x, y);
				let mut redraw = hit != self.hovered;
				self.hovered = hit;
				if let Some(Hit::Choice(index)) = hit
					&& index != self.selected
				{
					self.selected = index;
					redraw = true;
				}
				if redraw { Flow::Redraw } else { Flow::Idle }
			}
			Input::Text(text) if matches!(self.question, Question::Text { .. }) => {
				let line = text.lines().next().unwrap_or_default();
				self.entered.push_str(line);
				Flow::Redraw
			}
			Input::Backspace => {
				self.entered.pop();
				Flow::Redraw
			}
			Input::Clear => {
				self.entered.clear();
				Flow::Redraw
			}
			Input::Text(_) => Flow::Idle,
		}
	}
}

#[cfg(test)]
mod tests {
	use std::borrow::Cow;

	use remowt_ui::paint::{Fonts, Size};
	use remowt_ui::{App as _, Flow, Input};
	use tokio::sync::oneshot;
	use tokio::sync::oneshot::error::TryRecvError;

	use super::{Answer, Dialog, Hit, MAX_CHARS, Question, clean, too_long};
	use crate::{Prompt, Source};

	fn dialog(question: Question) -> (Dialog, oneshot::Receiver<Answer>) {
		let prompt = Prompt::new("Password: ")
			.source(Source(Cow::Borrowed("ssh host: a")))
			.source(Source(Cow::Borrowed("sudo")));
		let (answer, answered) = oneshot::channel();
		(Dialog::new(&prompt, question, answer), answered)
	}

	fn show(dialog: &mut Dialog, max: Size) {
		let mut fonts = Fonts::load().expect("fonts");
		dialog.layout(&mut fonts, max).expect("it fits");
		dialog.presented(dialog.span());
	}

	fn choice() -> Question {
		Question::Choice(vec!["No".to_owned(), "Yes".to_owned()])
	}

	#[test]
	fn the_first_variant_is_preselected() {
		let (mut dialog, mut answered) = dialog(choice());
		assert_eq!(dialog.title, "Password");
		assert_eq!(dialog.source, "ssh host: a  \u{203a}  sudo");
		assert_eq!(dialog.input(Input::Text("y".to_owned())), Flow::Idle);
		assert_eq!(dialog.input(Input::Enter), Flow::Idle, "not shown yet");
		show(&mut dialog, MAX);
		assert_eq!(dialog.input(Input::Enter), Flow::Done);
		assert_eq!(answered.try_recv(), Ok(Answer::Chosen(0)));
	}

	#[test]
	fn selection_wraps_around() {
		let (mut dialog, mut answered) = dialog(choice());
		show(&mut dialog, MAX);
		dialog.input(Input::Up);
		dialog.input(Input::Enter);
		assert_eq!(answered.try_recv(), Ok(Answer::Chosen(1)));
	}

	#[test]
	fn escape_answers_nothing() {
		let (mut dialog, mut answered) = dialog(choice());
		assert_eq!(dialog.input(Input::Escape), Flow::Done);
		assert_eq!(answered.try_recv(), Err(TryRecvError::Closed));
	}

	#[test]
	fn only_the_first_line_of_a_paste_is_entered() {
		let (mut dialog, mut answered) = dialog(Question::Text { echo: false });
		dialog.input(Input::Text("pass\u{43f}x".to_owned()));
		dialog.input(Input::Backspace);
		dialog.input(Input::Text("word\nsecond\n".to_owned()));
		show(&mut dialog, MAX);
		dialog.input(Input::Enter);
		assert_eq!(
			answered.try_recv(),
			Ok(Answer::Entered("pass\u{43f}word".to_owned()))
		);
	}

	#[test]
	fn text_cannot_reorder_or_break_its_line() {
		assert_eq!(clean("a\u{202e}b\x1bc", false), "a\u{fffd}b\u{fffd}c");
		assert_eq!(clean("host\nKey: x", false), "host Key: x");
		assert_eq!(clean("one\ntwo", true), "one\ntwo");
		assert_eq!(clean(&"x".repeat(5000), true).len(), 5000);
	}

	const MAX: Size = Size {
		width: 800.0,
		height: 600.0,
	};

	#[test]
	fn the_label_rises_with_the_focus_and_stays_over_text() {
		let Ok(mut fonts) = Fonts::load() else {
			return;
		};
		let (mut dlg, _answered) = dialog(Question::Text { echo: false });
		let raised = |dlg: &Dialog| dlg.motion(dlg.label, dlg.floats());
		dlg.layout(&mut fonts, MAX);
		assert!(!dlg.animating());
		assert_eq!(dlg.input(Input::Focused(true)), Flow::Redraw);
		dlg.layout(&mut fonts, MAX);
		assert!(dlg.animating());
		assert_eq!(raised(&dlg), 0.0);
		std::thread::sleep(super::FIELD_MOTION);
		dlg.layout(&mut fonts, MAX);
		assert!(!dlg.animating());
		assert_eq!(raised(&dlg), 1.0);

		dlg.input(Input::Text("a".to_owned()));
		dlg.input(Input::Focused(false));
		dlg.layout(&mut fonts, MAX);
		assert_eq!(raised(&dlg), 1.0);

		dlg.input(Input::Clear);
		dlg.still = true;
		dlg.layout(&mut fonts, MAX);
		assert!(!dlg.animating());
		assert_eq!(raised(&dlg), 0.0);
	}

	#[test]
	fn a_long_title_stays_a_heading() {
		let Ok(mut fonts) = Fonts::load() else {
			return;
		};
		let (mut dlg, _answered) = dialog(Question::Text { echo: true });
		assert!(dlg.title_in_field(&mut fonts, 400.0));
		dlg.title = "Verification code ".repeat(20);
		assert!(!dlg.title_in_field(&mut fonts, 400.0));
		let (dlg, _answered) = dialog(choice());
		assert!(!dlg.title_in_field(&mut fonts, 400.0));
	}

	#[test]
	fn footer_cancel_and_accept_buttons_work() {
		let Ok(mut fonts) = Fonts::load() else {
			return;
		};
		let max = Size {
			width: 800.0,
			height: 600.0,
		};

		let (mut dlg, mut answered) = dialog(Question::Text { echo: true });
		dlg.input(Input::Text("secret".to_owned()));
		dlg.layout(&mut fonts, max);
		dlg.presented(dlg.span());
		let accept = dlg
			.hits
			.iter()
			.find(|(_, h)| *h == Hit::Accept)
			.expect("accept button")
			.0;
		assert_eq!(
			dlg.input(Input::Clicked {
				x: accept.x + 2.0,
				y: accept.y + 2.0,
			}),
			Flow::Done
		);
		assert_eq!(
			answered.try_recv(),
			Ok(Answer::Entered("secret".to_owned()))
		);

		let (mut dlg, mut answered) = dialog(Question::Text { echo: false });
		dlg.layout(&mut fonts, max);
		let cancel = dlg
			.hits
			.iter()
			.find(|(_, h)| *h == Hit::Cancel)
			.expect("cancel button")
			.0;
		assert_eq!(
			dlg.input(Input::Clicked {
				x: cancel.x + 2.0,
				y: cancel.y + 2.0,
			}),
			Flow::Done
		);
		assert_eq!(answered.try_recv(), Err(TryRecvError::Closed));
	}

	fn dangerous() -> (Prompt, String) {
		let command = format!("run {}&& rm -rf /LAST", "argument ".repeat(400));
		assert!(command.len() > 3000);
		(
			Prompt::new("Run").detail("Command", command.clone()),
			command,
		)
	}

	fn asked(prompt: &Prompt, question: Question) -> (Dialog, oneshot::Receiver<Answer>) {
		assert_eq!(too_long(prompt, &question), None);
		let (answer, answered) = oneshot::channel();
		(Dialog::new(prompt, question, answer), answered)
	}

	#[test]
	fn a_long_command_is_confirmed_only_after_its_end_was_shown() {
		let (prompt, command) = dangerous();
		let mut fonts = Fonts::load().expect("fonts");
		for question in [choice(), Question::Text { echo: false }] {
			let (mut dlg, mut answered) = asked(&prompt, question);
			assert_eq!(dlg.details[0].1, command);
			show(&mut dlg, MAX);
			assert!(dlg.overflows() && dlg.unread());
			assert!(!dlg.hits.iter().any(|(_, hit)| *hit == Hit::Accept));
			for _ in 0..30 {
				assert_eq!(dlg.input(Input::Enter), Flow::Idle);
			}
			if let Some((row, _)) = dlg.hits.iter().find(|(_, hit)| *hit == Hit::Choice(1)) {
				let (x, y) = (row.x + 2.0, row.y + 2.0);
				assert_eq!(dlg.input(Input::Clicked { x, y }), Flow::Redraw);
			}

			for _ in 0..30 {
				dlg.input(Input::PageDown);
				dlg.input(Input::Scrolled(1000.0));
			}
			assert!(dlg.offset <= dlg.view.height, "a part was passed unseen");
			assert_eq!(dlg.input(Input::Enter), Flow::Idle);

			let mut pages = 0;
			while dlg.unread() {
				dlg.input(Input::PageDown);
				dlg.layout(&mut fonts, MAX).expect("it fits");
				assert!(dlg.unread(), "drawn, but not yet presented");
				assert_eq!(dlg.input(Input::Enter), Flow::Idle);
				dlg.presented(dlg.span());
				pages += 1;
				assert!(pages < 50);
			}
			let end = dlg.body.as_ref().expect("a body").height;
			assert!(dlg.offset + dlg.view.height + 0.5 >= end);
			assert_eq!(answered.try_recv(), Err(TryRecvError::Empty));
			dlg.layout(&mut fonts, MAX).expect("it fits");
			assert!(dlg.hits.iter().any(|(_, hit)| *hit == Hit::Accept));
			assert_eq!(dlg.input(Input::Enter), Flow::Done);
			assert!(answered.try_recv().is_ok());
		}
	}

	#[test]
	fn nothing_is_left_out() {
		let mut prompt = Prompt::new("Run").message("line\n".repeat(40) + "last");
		for index in 0..20 {
			prompt = prompt.detail(format!("Detail {index}"), "value");
			prompt = prompt.source(Source(Cow::Owned(format!("part {index}"))));
		}
		let (mut dlg, _answered) = asked(&prompt, choice());
		assert_eq!(dlg.details.len(), 20);
		assert!(dlg.message.ends_with("last"));
		assert!(dlg.source.ends_with("part 19"));
		show(&mut dlg, MAX);
		assert!(dlg.unread());
		assert_eq!(dlg.input(Input::Escape), Flow::Done);
	}

	#[test]
	fn what_can_not_be_shown_is_not_asked() {
		let (prompt, _) = dangerous();
		let mut fonts = Fonts::load().expect("fonts");
		let (mut dlg, _answered) = asked(&prompt, choice());
		let small = Size {
			width: 480.0,
			height: 120.0,
		};
		assert_eq!(dlg.layout(&mut fonts, small), None);

		let prompt = Prompt::new("Run").detail("Command", "x".repeat(MAX_CHARS));
		let reason = too_long(&prompt, &choice()).expect("refused");
		assert!(reason.contains("characters"), "{reason}");
		let variants = Question::Choice(vec!["x".repeat(MAX_CHARS)]);
		assert!(too_long(&Prompt::new("Run"), &variants).is_some());
	}
}
