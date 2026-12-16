use std::io;

use crate::generated::remowt::pty;

impl From<io::Error> for pty::service::Error {
	fn from(e: io::Error) -> Self {
		pty::IoFailed {
			message: e.to_string(),
		}
		.into()
	}
}
