use std::io;

pub mod keyboard;
pub mod motion;
pub mod paint;
pub mod shm;
mod wayland;

pub use wayland::{show_prompt, show_window};

use crate::paint::{Canvas, Fonts, Size};

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("no wayland display: {0}")]
	Connect(#[from] wayland_client::ConnectError),
	#[error("listing the compositor's protocols failed: {0}")]
	Globals(#[from] wayland_client::globals::GlobalError),
	#[error("the compositor lacks a protocol: {0}")]
	Protocol(#[from] wayland_client::globals::BindError),
	#[error("the compositor ended the connection: {0}")]
	Dispatch(#[from] wayland_client::DispatchError),
	#[error("the connection to the compositor failed: {0}")]
	Wayland(#[from] wayland_client::backend::WaylandError),
	#[error("{0}")]
	Io(#[from] io::Error),
	#[error("the prompt does not fit on the screen, so it can not be shown whole")]
	TooLarge,
	#[error("no fonts are installed")]
	NoFonts,
	#[error("the compositor closed the surface")]
	Closed,
	#[error("cancelled")]
	Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
	Text(String),
	Enter,
	Escape,
	Up,
	Down,
	Next,
	Previous,
	Backspace,
	Clear,
	PageUp,
	PageDown,
	Scrolled(f32),
	Focused(bool),
	PointerMoved { x: f32, y: f32 },
	Clicked { x: f32, y: f32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
	Idle,
	Redraw,
	Done,
}

/// The part of some content that a frame shows.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Span {
	pub content: u64,
	pub top: f32,
	pub bottom: f32,
}

pub trait App: Send {
	/// Nothing when the app doesn't fit.
	fn layout(&mut self, fonts: &mut Fonts, max: Size) -> Option<Size>;
	fn draw(&self, fonts: &mut Fonts, canvas: &mut Canvas);
	fn input(&mut self, input: Input) -> Flow;
	fn animating(&self) -> bool {
		false
	}
	/// What the frame that is drawn now shows.
	fn span(&self) -> Span {
		Span::default()
	}
	/// The compositor showed a frame.
	fn presented(&mut self, _: Span) -> Flow {
		Flow::Idle
	}
}
