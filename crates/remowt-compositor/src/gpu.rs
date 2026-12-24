//! Which device applications draw with. They are only offered buffers whose rows are laid out
//! plainly, which can be read without any library of the device's driver.

use std::path::PathBuf;

use tracing::debug;

use crate::amdgpu::Copier;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gpu {
	Auto,
	None,
	Node(PathBuf),
}

impl std::str::FromStr for Gpu {
	type Err = std::convert::Infallible;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		Ok(match s {
			"auto" => Self::Auto,
			"none" => Self::None,
			node => Self::Node(node.into()),
		})
	}
}

impl Gpu {
	pub fn node(&self) -> Option<PathBuf> {
		match self {
			Self::None => None,
			Self::Node(node) => Some(node.clone()),
			Self::Auto => first_that_copies(),
		}
	}
}

/// Without its copy engine, a card is slower than drawing on the processor.
fn first_that_copies() -> Option<PathBuf> {
	let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
		.ok()?
		.filter_map(|entry| Some(entry.ok()?.path()))
		.filter(|path| {
			path.file_name()
				.is_some_and(|name| name.as_encoded_bytes().starts_with(b"renderD"))
		})
		.collect();
	nodes.sort();
	nodes.into_iter().find(|node| match Copier::open(node) {
		Ok(_) => true,
		Err(e) => {
			debug!(node = %node.display(), "not used by applications: {e}");
			false
		}
	})
}
