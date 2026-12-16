use std::io::ErrorKind;
use std::sync::Mutex;

use camino::Utf8PathBuf;
use remowt_link_shared::generated::remowt::fs::service;
pub use remowt_link_shared::generated::remowt::fs::service::Client as FsClient;
pub use remowt_link_shared::generated::remowt::fs::service::Error;
use remowt_link_shared::generated::remowt::fs::{InvalidUtf8, NotFound, Unknown};
use remowt_link_shared::{Address, BifConfig};
use tempfile::TempDir;

type Answer<T> = Result<T, Error>;

#[derive(Default)]
pub struct Fs {
	tempdirs: Mutex<Vec<TempDir>>,
}

impl Fs {
	pub fn new() -> Self {
		Self::default()
	}
}

impl Fs {
	async fn read_file_tiny(&self, path: Utf8PathBuf) -> Result<Vec<u8>, Error> {
		match tokio::fs::read(path).await {
			Ok(v) => Ok(v),
			Err(e) if e.kind() == ErrorKind::NotFound => Err(Error::NotFound(NotFound {})),
			_ => Err(Error::Unknown(Unknown {})),
		}
	}
	async fn file_exists(&self, path: Utf8PathBuf) -> bool {
		tokio::fs::try_exists(path).await.unwrap_or(false)
	}
	async fn read_dir_raw(&self, path: Utf8PathBuf) -> Result<Vec<Utf8PathBuf>, Error> {
		let mut dir = match tokio::fs::read_dir(path).await {
			Ok(dir) => dir,
			Err(e) if e.kind() == ErrorKind::NotFound => return Err(Error::NotFound(NotFound {})),
			Err(_) => return Err(Error::Unknown(Unknown {})),
		};
		let mut out = Vec::new();
		while let Ok(Some(entry)) = dir.next_entry().await {
			let name = Utf8PathBuf::try_from(entry.file_name())
				.map_err(|_| Error::InvalidUtf8(InvalidUtf8 {}))?;
			out.push(name);
		}
		Ok(out)
	}
	async fn mktemp_dir_raw(&self) -> Result<Utf8PathBuf, Error> {
		let dir = tempfile::Builder::new()
			.prefix("remowt.")
			.tempdir()
			.map_err(|_| Error::Unknown(Unknown {}))?;
		let mut tempdirs = self.tempdirs.lock().expect("not poisoned");
		let path = Utf8PathBuf::try_from(dir.path().to_owned())
			.map_err(|_| Error::InvalidUtf8(InvalidUtf8 {}));
		tempdirs.push(dir);
		path
	}
	async fn rm_file(&self, path: Utf8PathBuf) -> Result<(), Error> {
		match tokio::fs::remove_file(path).await {
			Ok(()) => Ok(()),
			Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
			Err(_) => Err(Error::Unknown(Unknown {})),
		}
	}
}

impl service::Server<BifConfig> for Fs {
	async fn read_file_tiny(&self, _from: Address, path: Utf8PathBuf) -> Answer<Vec<u8>> {
		Fs::read_file_tiny(self, path).await
	}
	async fn file_exists(&self, _from: Address, path: Utf8PathBuf) -> Result<bool, Error> {
		Ok(Fs::file_exists(self, path).await)
	}
	async fn read_dir_raw(&self, _from: Address, path: Utf8PathBuf) -> Answer<Vec<Utf8PathBuf>> {
		Fs::read_dir_raw(self, path).await
	}
	async fn mktemp_dir_raw(&self, _from: Address) -> Answer<Utf8PathBuf> {
		Fs::mktemp_dir_raw(self).await
	}
	async fn rm_file(&self, _from: Address, path: Utf8PathBuf) -> Answer<()> {
		Fs::rm_file(self, path).await
	}
}
