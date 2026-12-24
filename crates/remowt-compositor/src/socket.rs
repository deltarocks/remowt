use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sys::stat::{Mode, umask};
use tracing::warn;

pub struct Socket(PathBuf);

impl Drop for Socket {
	fn drop(&mut self) {
		let _ = std::fs::remove_file(&self.0);
	}
}

pub fn listen(path: &Path, serve: impl Fn(UnixStream) + Send + 'static) -> io::Result<Socket> {
	if UnixStream::connect(path).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused) {
		std::fs::remove_file(path)?;
	}
	let before = umask(Mode::S_IRWXG | Mode::S_IRWXO);
	let listener = UnixListener::bind(path);
	umask(before);
	let listener = listener?;
	std::thread::spawn(move || {
		for stream in listener.incoming() {
			match stream {
				Ok(stream) => serve(stream),
				Err(e) => {
					warn!("accepting a viewer failed: {e}");
					std::thread::sleep(Duration::from_millis(100));
				}
			}
		}
	});
	Ok(Socket(path.to_owned()))
}
