use std::io;

use crate::generated::remowt::{pty, subprocess};

impl From<io::Error> for pty::service::Error {
	fn from(e: io::Error) -> Self {
		pty::IoFailed {
			message: e.to_string(),
		}
		.into()
	}
}

impl From<io::Error> for subprocess::service::Error {
	fn from(e: io::Error) -> Self {
		subprocess::IoFailed {
			message: e.to_string(),
		}
		.into()
	}
}
