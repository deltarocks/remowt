use remowt_ui::paint::{Canvas, Color, Fonts, Overflow, Rect, Size, Style, Text};
use remowt_ui::{App, Flow, Input};
use tokio::sync::oneshot;

use crate::Prompt;

const BACKGROUND: Color = Color(0xff24_262b);
const BORDER: Color = Color(0xff4a_4f59);
const FIELD: Color = Color(0xff17_181b);
const SELECTED: Color = Color(0xff3b_64c4);
const TEXT: Color = Color(0xffec_edee);
const MUTED: Color = Color(0xffa2_a8b2);
const ERROR: Color = Color(0xfff0_7178);

const WIDTH: f32 = 520.0;
const PADDING: f32 = 20.0;
const GAP: f32 = 12.0;
const LABEL_WIDTH: f32 = 110.0;
const ROW_PADDING: f32 = 7.0;

const MAX_DETAILS: usize = 8;
const MAX_ROWS: usize = 8;
const MAX_CHARS: usize = 2000;
const MESSAGE_LINES: [usize; 4] = [12, 6, 3, 1];

const TITLE_STYLE: Style = Style {
	size: 18.0,
	bold: true,
	monospace: false,
	color: TEXT,
};
const BODY_STYLE: Style = Style {
	size: 14.0,
	bold: false,
	monospace: false,
	color: TEXT,
};
const SMALL_STYLE: Style = Style {
	size: 13.0,
	bold: false,
	monospace: false,
	color: MUTED,
};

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

pub(crate) struct Dialog {
	title: String,
	source: String,
	message: String,
	details: Vec<(String, String)>,
	question: Question,
	selected: usize,
	entered: String,
	answer: Option<oneshot::Sender<Answer>>,

	size: Size,
	boxes: Vec<(Rect, f32, Color)>,
	texts: Vec<(Text, f32, f32)>,
	rows: Vec<(Rect, usize)>,
}

fn changes_direction(c: char) -> bool {
	matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn clean(text: &str, keep_lines: bool) -> String {
	let mut out: String = text
		.chars()
		.take(MAX_CHARS)
		.map(|c| match c {
			'\n' | '\u{2028}' | '\u{2029}' if keep_lines => '\n',
			'\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => ' ',
			c if c.is_control() || changes_direction(c) => char::REPLACEMENT_CHARACTER,
			c => c,
		})
		.collect();
	if text.chars().nth(MAX_CHARS).is_some() {
		out.push_str("...");
	}
	out.trim().to_owned()
}

impl Dialog {
	pub(crate) fn new(
		prompt: &Prompt,
		question: Question,
		answer: oneshot::Sender<Answer>,
	) -> Self {
		let source: Vec<String> = prompt.source.iter().map(|s| clean(&s.0, false)).collect();
		let mut details: Vec<(String, String)> = prompt
			.details
			.iter()
			.take(MAX_DETAILS)
			.map(|d| (clean(&d.label, false), clean(&d.value, false)))
			.collect();
		if prompt.details.len() > MAX_DETAILS {
			details.push((
				String::new(),
				format!("{} more not shown", prompt.details.len() - MAX_DETAILS),
			));
		}
		let title = clean(&prompt.title, false);
		let question = match question {
			Question::Choice(variants) => {
				Question::Choice(variants.iter().map(|v| clean(v, false)).collect())
			}
			question => question,
		};
		Self {
			title: title.strip_suffix(':').unwrap_or(&title).to_owned(),
			source: source.join(" -> "),
			message: clean(&prompt.message, true),
			details,
			question,
			selected: 0,
			entered: String::new(),
			answer: Some(answer),
			size: Size {
				width: 0.0,
				height: 0.0,
			},
			boxes: Vec::new(),
			texts: Vec::new(),
			rows: Vec::new(),
		}
	}

	fn choices(&self) -> usize {
		match &self.question {
			Question::Choice(variants) => variants.len(),
			_ => 0,
		}
	}

	fn finish(&mut self, answer: Option<Answer>) -> Flow {
		let sender = self.answer.take();
		if let (Some(sender), Some(answer)) = (sender, answer) {
			let _ = sender.send(answer);
		}
		Flow::Done
	}

	fn accept(&mut self) -> Flow {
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

	fn row_at(&self, x: f32, y: f32) -> Option<usize> {
		self.rows
			.iter()
			.find(|(rect, _)| rect.contains(x, y))
			.map(|(_, index)| *index)
	}

	fn arrange(&mut self, fonts: &mut Fonts, width: f32, message_lines: usize) -> f32 {
		self.boxes.clear();
		self.texts.clear();
		self.rows.clear();
		let inner = width - PADDING * 2.0;
		let mut y = PADDING;

		if !self.source.is_empty() {
			let text = fonts.text(
				&self.source,
				SMALL_STYLE,
				inner,
				Overflow::Wrap { lines: 3 },
			);
			y += self.place(text, PADDING, y) + 4.0;
		}
		let title_style = Style {
			color: match self.question {
				Question::Message { error: true } => ERROR,
				_ => TEXT,
			},
			..TITLE_STYLE
		};
		if !self.title.is_empty() {
			let text = fonts.text(&self.title, title_style, inner, Overflow::Wrap { lines: 2 });
			y += self.place(text, PADDING, y) + GAP;
		}
		if !self.message.is_empty() {
			let overflow = Overflow::Wrap {
				lines: message_lines,
			};
			let text = fonts.text(&self.message, BODY_STYLE, inner, overflow);
			y += self.place(text, PADDING, y) + GAP;
		}
		for (label, value) in self.details.clone() {
			let lines = Overflow::Wrap { lines: 3 };
			let label = fonts.text(&label, SMALL_STYLE, LABEL_WIDTH - 8.0, lines);
			let value = fonts.text(&value, BODY_STYLE, inner - LABEL_WIDTH, lines);
			let height = self.place(label, PADDING, y + 0.5);
			y += height.max(self.place(value, PADDING + LABEL_WIDTH, y)) + 4.0;
		}
		if !self.details.is_empty() {
			y += GAP - 4.0;
		}

		match self.question.clone() {
			Question::Choice(variants) => {
				let first = self
					.selected
					.saturating_sub(MAX_ROWS / 2)
					.min(variants.len().saturating_sub(MAX_ROWS));
				for (index, variant) in variants.iter().enumerate().skip(first).take(MAX_ROWS) {
					let text = fonts.text(
						variant,
						BODY_STYLE,
						inner - PADDING,
						Overflow::Wrap { lines: 2 },
					);
					let rect = Rect {
						x: PADDING,
						y,
						width: inner,
						height: text.size().height + ROW_PADDING * 2.0,
					};
					if index == self.selected {
						self.boxes.push((rect, 6.0, SELECTED));
					}
					self.rows.push((rect, index));
					self.place(text, PADDING * 1.5, y + ROW_PADDING);
					y += rect.height;
				}
			}
			Question::Text { echo } => {
				let shown = if echo {
					clean(&self.entered, false)
				} else {
					"\u{2022}".repeat(self.entered.chars().count())
				};
				let line = if shown.is_empty() { " " } else { &shown };
				let text = fonts.text(line, BODY_STYLE, inner - PADDING, Overflow::KeepEnd);
				let Size {
					width: text_width,
					height,
				} = text.size();
				let field = Rect {
					x: PADDING,
					y,
					width: inner,
					height: height + ROW_PADDING * 2.0,
				};
				self.boxes.push((field, 6.0, FIELD));
				let end = if shown.is_empty() { 0.0 } else { text_width };
				let caret = Rect {
					x: PADDING * 1.5 + end + 1.0,
					y: y + ROW_PADDING + 1.0,
					width: 1.5,
					height: height - 2.0,
				};
				self.boxes.push((caret, 0.0, TEXT));
				self.place(text, PADDING * 1.5, y + ROW_PADDING);
				y += field.height;
			}
			Question::Message { .. } => {
				let text = fonts.text(
					"Close",
					BODY_STYLE,
					inner - PADDING,
					Overflow::Wrap { lines: 1 },
				);
				let rect = Rect {
					x: PADDING,
					y,
					width: text.size().width + PADDING,
					height: text.size().height + ROW_PADDING * 2.0,
				};
				self.boxes.push((rect, 6.0, SELECTED));
				self.rows.push((rect, 0));
				self.place(text, PADDING * 1.5, y + ROW_PADDING);
				y += rect.height;
			}
		}
		y + PADDING
	}

	fn place(&mut self, text: Text, x: f32, y: f32) -> f32 {
		let height = text.size().height;
		self.texts.push((text, x, y));
		height
	}
}

impl App for Dialog {
	fn layout(&mut self, fonts: &mut Fonts, max: Size) -> Size {
		let width = WIDTH.min(max.width);
		let mut height = 0.0;
		for lines in MESSAGE_LINES {
			height = self.arrange(fonts, width, lines);
			if height <= max.height {
				break;
			}
		}
		self.size = Size { width, height };
		self.size
	}

	fn draw(&self, fonts: &mut Fonts, canvas: &mut Canvas) {
		let outer = Rect {
			x: 0.0,
			y: 0.0,
			width: self.size.width,
			height: self.size.height,
		};
		let inner = Rect {
			x: 1.0,
			y: 1.0,
			width: outer.width - 2.0,
			height: outer.height - 2.0,
		};
		canvas.fill(outer, 10.0, BORDER);
		canvas.fill(inner, 9.0, BACKGROUND);
		for (rect, radius, color) in &self.boxes {
			canvas.fill(*rect, *radius, *color);
		}
		for (text, x, y) in &self.texts {
			canvas.text(fonts, text, *x, *y);
		}
	}

	fn input(&mut self, input: Input) -> Flow {
		match input {
			Input::Enter => self.accept(),
			Input::Escape => match self.question {
				Question::Message { .. } => self.accept(),
				_ => self.finish(None),
			},
			Input::Up | Input::Previous => self.select(-1),
			Input::Down | Input::Next => self.select(1),
			Input::Clicked { x, y } => match self.row_at(x, y) {
				Some(index) => {
					self.selected = index;
					self.accept()
				}
				None => Flow::Idle,
			},
			Input::PointerMoved { x, y } => match self.row_at(x, y) {
				Some(index) if index != self.selected => {
					self.selected = index;
					Flow::Redraw
				}
				_ => Flow::Idle,
			},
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

	use remowt_ui::{App as _, Flow, Input};
	use tokio::sync::oneshot;
	use tokio::sync::oneshot::error::TryRecvError;

	use super::{Answer, Dialog, Question, clean};
	use crate::{Prompt, Source};

	fn dialog(question: Question) -> (Dialog, oneshot::Receiver<Answer>) {
		let prompt = Prompt::new("Password: ")
			.source(Source(Cow::Borrowed("ssh host: a")))
			.source(Source(Cow::Borrowed("sudo")));
		let (answer, answered) = oneshot::channel();
		(Dialog::new(&prompt, question, answer), answered)
	}

	fn choice() -> Question {
		Question::Choice(vec!["No".to_owned(), "Yes".to_owned()])
	}

	#[test]
	fn the_first_variant_is_preselected() {
		let (mut dialog, mut answered) = dialog(choice());
		assert_eq!(dialog.title, "Password");
		assert_eq!(dialog.source, "ssh host: a -> sudo");
		assert_eq!(dialog.input(Input::Text("y".to_owned())), Flow::Idle);
		assert_eq!(dialog.input(Input::Enter), Flow::Done);
		assert_eq!(answered.try_recv(), Ok(Answer::Chosen(0)));
	}

	#[test]
	fn selection_wraps_around() {
		let (mut dialog, mut answered) = dialog(choice());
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
		assert!(clean(&"x".repeat(5000), true).ends_with("x..."));
	}
}
