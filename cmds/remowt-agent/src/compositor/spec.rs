use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::supervised::place::{Held, Place};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Keyboard {
	pub rules: Option<String>,
	pub model: Option<String>,
	pub layout: Option<String>,
	pub variant: Option<String>,
	pub options: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
	#[default]
	Vnc,
	Windows,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Spec {
	pub name: String,
	#[serde(default)]
	pub mode: Mode,
	pub width: u16,
	pub height: u16,
	pub keyboard: Keyboard,
	pub gpu: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Running {
	pub pid: i32,
	pub spec: Spec,
	pub display: PathBuf,
	pub bus: String,
	pub unit: Option<String>,
}

impl Held for Running {
	fn pid(&self) -> i32 {
		self.pid
	}
}

impl Running {
	pub fn env(&self) -> [(&'static str, String); 3] {
		[
			("WAYLAND_DISPLAY", self.display.display().to_string()),
			("XDG_SESSION_TYPE", "wayland".to_owned()),
			("DBUS_SESSION_BUS_ADDRESS", self.bus.clone()),
		]
	}
}

impl Mode {
	pub fn viewers(self, place: &Place) -> PathBuf {
		place.dir().join(match self {
			Self::Vnc => "vnc",
			Self::Windows => "windows",
		})
	}
}
