use std::fs::{DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, fcntl};
use nix::libc;
use nix::unistd::{Pid, getuid};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const LOCK: &str = ".lock";
const MAX_NAME: usize = 64;
const MAX_SOCKET: usize = 107;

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

pub trait Held: Serialize + DeserializeOwned {
	fn pid(&self) -> i32;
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

pub fn base(kind: &str) -> io::Result<PathBuf> {
	let uid = getuid();
	let runtime = std::env::var_os("XDG_RUNTIME_DIR")
		.map(PathBuf::from)
		.into_iter()
		.chain([PathBuf::from(format!("/run/user/{uid}"))])
		.find(|dir| dir.is_absolute() && dir.is_dir());
	let base = match runtime {
		Some(dir) => dir.join(format!("remowt-{kind}")),
		None => PathBuf::from(format!("/tmp/remowt-{kind}-{uid}")),
	};
	match private_dir(&base) {
		Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
		_ => {}
	}
	let meta = std::fs::symlink_metadata(&base)?;
	if !meta.is_dir() || meta.uid() != uid.as_raw() || meta.mode() & 0o077 != 0 {
		return Err(io::Error::other(format!(
			"{} is not a private directory of this user",
			base.display()
		)));
	}
	Ok(base)
}

fn private_dir(path: &Path) -> io::Result<()> {
	DirBuilder::new().mode(0o700).create(path)
}

fn whole_file() -> libc::flock {
	libc::flock {
		l_type: libc::F_WRLCK as libc::c_short,
		l_whence: libc::SEEK_SET as libc::c_short,
		l_start: 0,
		l_len: 0,
		l_pid: 0,
	}
}

pub struct Place {
	base: PathBuf,
	name: String,
}

impl Place {
	pub fn new(base: PathBuf, name: &str) -> Result<Self, String> {
		let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
		if name.is_empty() || name.len() > MAX_NAME || !name.chars().all(plain) {
			return Err(format!(
				"the name {name:?} is not 1 to {MAX_NAME} of the characters a-z, A-Z, 0-9, '-', '_' and '.'"
			));
		}
		let place = Self {
			base,
			name: name.to_owned(),
		};
		let longest = place.dir().join("wayland-1");
		if longest.as_os_str().len() > MAX_SOCKET {
			return Err(format!(
				"the sockets in {} would have too long paths",
				place.dir().display()
			));
		}
		Ok(place)
	}

	pub fn all(base: &Path) -> io::Result<Vec<Self>> {
		let mut places = Vec::new();
		for entry in std::fs::read_dir(base)? {
			let file = entry?.file_name();
			if let Some(name) = file.to_str().and_then(|file| file.strip_suffix(LOCK))
				&& let Ok(place) = Self::new(base.to_owned(), name)
			{
				places.push(place);
			}
		}
		places.sort_by(|a, b| a.name.cmp(&b.name));
		Ok(places)
	}

	fn lock(&self) -> PathBuf {
		self.base.join(format!("{}{LOCK}", self.name))
	}

	pub fn dir(&self) -> PathBuf {
		self.base.join(format!("{}.d", self.name))
	}

	pub fn viewers(&self, mode: Mode) -> PathBuf {
		self.dir().join(match mode {
			Mode::Vnc => "vnc",
			Mode::Windows => "windows",
		})
	}

	pub fn bus(&self) -> PathBuf {
		self.dir().join("bus")
	}

	pub fn log(&self) -> PathBuf {
		self.dir().join("log")
	}

	fn session(&self) -> PathBuf {
		self.dir().join("session.json")
	}

	pub fn holder(&self) -> io::Result<Option<Pid>> {
		let lock = match File::options().write(true).open(self.lock()) {
			Ok(lock) => lock,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
			Err(e) => return Err(e),
		};
		let mut range = whole_file();
		fcntl(&lock, FcntlArg::F_GETLK(&mut range))?;
		Ok((range.l_type != libc::F_UNLCK as libc::c_short).then(|| Pid::from_raw(range.l_pid)))
	}

	pub fn take(&self) -> io::Result<Option<File>> {
		loop {
			let lock = File::options()
				.write(true)
				.create(true)
				.truncate(false)
				.mode(0o600)
				.open(self.lock())?;
			match fcntl(&lock, FcntlArg::F_SETLK(&whole_file())) {
				Ok(_) => {}
				Err(Errno::EAGAIN | Errno::EACCES) => return Ok(None),
				Err(e) => return Err(e.into()),
			}
			let taken = lock.metadata()?.ino();
			if std::fs::metadata(self.lock()).is_ok_and(|current| current.ino() == taken) {
				return Ok(Some(lock));
			}
		}
	}

	pub fn release(&self, lock: File) -> io::Result<()> {
		std::fs::remove_file(self.lock())?;
		drop(lock);
		Ok(())
	}

	pub fn running<T: Held>(&self) -> io::Result<Option<T>> {
		let Some(holder) = self.holder()? else {
			return Ok(None);
		};
		let session = match std::fs::read(self.session()) {
			Ok(session) => session,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
			Err(e) => return Err(e),
		};
		let running: T = serde_json::from_slice(&session)?;
		Ok((running.pid() == holder.as_raw()).then_some(running))
	}

	pub fn fresh_dir(&self) -> io::Result<()> {
		self.clear()?;
		private_dir(&self.dir())
	}

	pub fn announce(&self, running: &impl Held) -> io::Result<()> {
		let written = self.dir().join("session.json.new");
		std::fs::write(&written, serde_json::to_vec(running)?)?;
		std::fs::rename(written, self.session())
	}

	pub fn withdraw(&self) {
		let _ = std::fs::remove_file(self.session());
	}

	pub fn clear(&self) -> io::Result<()> {
		match std::fs::remove_dir_all(self.dir()) {
			Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
			_ => Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::Place;

	#[test]
	fn a_name_is_a_plain_file_name() {
		for name in ["", "a/b", "a b", "../x", "a\0", &"a".repeat(65)] {
			assert!(Place::new("/base".into(), name).is_err(), "{name}");
		}
		for name in ["..", "WK-101_x.y"] {
			let place = Place::new("/base".into(), name).expect("plain");
			assert_eq!(place.dir().parent(), Some("/base".as_ref()));
		}
		let deep = format!("/{}", "b".repeat(100));
		assert!(Place::new(deep.into(), "a").is_err());
	}

	#[test]
	fn names_like_locks_do_not_collide() {
		let a = Place::new("/base".into(), "a").expect("plain");
		let b = Place::new("/base".into(), "a.lock").expect("plain");
		assert_ne!(a.lock(), b.lock());
		assert_ne!(a.lock(), b.dir());
		assert_ne!(a.dir(), b.lock());
	}
}
