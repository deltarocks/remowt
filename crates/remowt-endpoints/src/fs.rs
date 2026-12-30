use std::io::{self, ErrorKind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use bifrostlink::{PipeReader, PipeWriter, Resource};
use camino::{Utf8Path, Utf8PathBuf};
use rand::Rng as _;
use remowt_link_shared::generated::remowt::fs::service;
pub use remowt_link_shared::generated::remowt::fs::service::Client as FsClient;
pub use remowt_link_shared::generated::remowt::fs::service::Error;
pub use remowt_link_shared::generated::remowt::fs::{
	DirEntry, EntryKind, FileRead, FileWrite, TempDir, WriteSpec,
};
use remowt_link_shared::generated::remowt::fs::{
	InvalidUtf8, NotFound, ReadFailed, Unknown, WriteFailed, file_write, temp_dir,
};
use remowt_link_shared::{Address, BifConfig};
use tokio::io::AsyncWriteExt as _;
use tokio::task::JoinHandle;
use tracing::debug;

use crate::resume::ResumeId;

type Answer<T> = Result<T, Error>;

#[derive(Default)]
pub struct Fs;

impl Fs {
	pub fn new() -> Self {
		Self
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
	async fn mktemp_dir_raw(&self) -> Result<Resource<Utf8PathBuf>, Error> {
		let (path, dir) = with_path(data_dir())?;
		Ok(Resource::new(path, move || drop(dir)))
	}
	async fn rm_file(&self, path: Utf8PathBuf) -> Result<(), Error> {
		match tokio::fs::remove_file(path).await {
			Ok(()) => Ok(()),
			Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
			Err(_) => Err(Error::Unknown(Unknown {})),
		}
	}
}

fn data_dir() -> io::Result<tempfile::TempDir> {
	tempfile::Builder::new().prefix("remowt.").tempdir()
}

#[cfg(unix)]
fn socket_dir() -> io::Result<tempfile::TempDir> {
	remowt_link_shared::socket::private_dir("remowt.")
}

#[cfg(not(unix))]
fn socket_dir() -> io::Result<tempfile::TempDir> {
	data_dir()
}

fn with_path(dir: io::Result<tempfile::TempDir>) -> Answer<(Utf8PathBuf, tempfile::TempDir)> {
	let dir = dir.map_err(|_| Error::Unknown(Unknown {}))?;
	let path = Utf8PathBuf::try_from(dir.path().to_owned())
		.map_err(|_| Error::InvalidUtf8(InvalidUtf8 {}))?;
	Ok((path, dir))
}

struct TempDirHandle {
	resume: ResumeId,
	path: Utf8PathBuf,
	_dir: tempfile::TempDir,
}

impl temp_dir::Server for TempDirHandle {
	fn resume_id(&self) -> Option<Vec<u8>> {
		self.resume.bytes()
	}

	async fn path(&self) -> Result<Utf8PathBuf, temp_dir::Error> {
		Ok(self.path.clone())
	}
}

fn write_failed(message: impl ToString) -> WriteFailed {
	WriteFailed {
		message: message.to_string(),
	}
}

type Copied = io::Result<(tokio::fs::File, u64)>;

struct PendingWrite {
	temp: Utf8PathBuf,
	target: Utf8PathBuf,
	copy: Mutex<Option<JoinHandle<Copied>>>,
	committed: AtomicBool,
}

impl PendingWrite {
	async fn commit(&self, copy: JoinHandle<Copied>, len: u64) -> io::Result<()> {
		let (file, received) = copy.await.map_err(io::Error::other)??;
		if received != len {
			return Err(io::Error::other(format!(
				"received {received} of {len} bytes"
			)));
		}
		file.sync_all().await?;
		drop(file);
		tokio::fs::rename(&self.temp, &self.target).await?;
		#[cfg(unix)]
		if let Some(dir) = self.target.parent() {
			tokio::fs::File::open(dir).await?.sync_all().await?;
		}
		Ok(())
	}
}

impl file_write::Server for PendingWrite {
	async fn finish(&self, len: u64) -> Result<(), file_write::Error> {
		let copy = self
			.copy
			.lock()
			.expect("not poisoned")
			.take()
			.ok_or_else(|| write_failed("the write was already finished"))?;
		match self.commit(copy, len).await {
			Ok(()) => {
				self.committed.store(true, Ordering::Release);
				debug!(target = %self.target, "file written");
				Ok(())
			}
			Err(e) => {
				let _ = tokio::fs::remove_file(&self.temp).await;
				Err(write_failed(format!("{}: {e}", self.target)).into())
			}
		}
	}
}

impl Drop for PendingWrite {
	fn drop(&mut self) {
		if self.committed.load(Ordering::Acquire) {
			return;
		}
		let copy = self.copy.get_mut().expect("not poisoned").take();
		if let Some(copy) = &copy {
			copy.abort();
		}
		debug!(target = %self.target, "the write was released before it finished");
		#[cfg(unix)]
		let _ = std::fs::remove_file(&self.temp);
		#[cfg(not(unix))]
		{
			let temp = self.temp.clone();
			match (copy, tokio::runtime::Handle::try_current()) {
				(Some(copy), Ok(runtime)) => {
					runtime.spawn(async move {
						let _ = copy.await;
						let _ = tokio::fs::remove_file(&temp).await;
					});
				}
				_ => {
					let _ = std::fs::remove_file(&temp);
				}
			}
		}
	}
}

#[cfg(unix)]
fn create_parents(dir: &Utf8Path, mode: u32) -> io::Result<()> {
	use std::os::unix::fs::DirBuilderExt as _;
	std::fs::DirBuilder::new()
		.recursive(true)
		.mode(mode)
		.create(dir)
}

#[cfg(unix)]
async fn create_temp(path: &Utf8Path, mode: Option<u32>) -> io::Result<tokio::fs::File> {
	use std::os::unix::fs::PermissionsExt as _;
	let file = tokio::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(mode.unwrap_or(0o666))
		.open(path)
		.await?;
	if let Some(mode) = mode {
		file.set_permissions(std::fs::Permissions::from_mode(mode))
			.await?;
	}
	Ok(file)
}

#[cfg(not(unix))]
fn create_parents(_dir: &Utf8Path, _mode: u32) -> io::Result<()> {
	Err(io::Error::other("directory modes are unix-only"))
}

#[cfg(not(unix))]
async fn create_temp(path: &Utf8Path, mode: Option<u32>) -> io::Result<tokio::fs::File> {
	if mode.is_some() {
		return Err(io::Error::other("file modes are unix-only"));
	}
	tokio::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(path)
		.await
}

#[cfg(unix)]
fn metadata_mode(meta: &std::fs::Metadata) -> Option<u32> {
	use std::os::unix::fs::PermissionsExt as _;
	Some(meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn metadata_mode(_meta: &std::fs::Metadata) -> Option<u32> {
	None
}

fn entry_from_meta(name: Utf8PathBuf, meta: &std::fs::Metadata) -> DirEntry {
	let kind = if meta.is_file() {
		EntryKind::File(meta.len())
	} else if meta.is_dir() {
		EntryKind::Dir
	} else {
		EntryKind::Other
	};
	DirEntry {
		name,
		kind,
		mode: metadata_mode(meta),
	}
}

fn read_failed(message: impl Into<String>) -> ReadFailed {
	ReadFailed {
		message: message.into(),
	}
}

impl Fs {
	async fn write_file(&self, spec: WriteSpec, data: PipeReader) -> Result<FileWrite, Error> {
		let WriteSpec {
			path,
			mode,
			parents,
		} = spec;
		let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
			return Err(write_failed(format!("{path} names no file")).into());
		};
		if !path.is_absolute() {
			return Err(write_failed(format!("{path} is not absolute")).into());
		}
		if let Some(mode) = parents {
			create_parents(dir, mode).map_err(|e| write_failed(format!("creating {dir}: {e}")))?;
		}
		let mut from = data
			.connect()
			.await
			.map_err(|e| write_failed(format!("connecting the data pipe: {e}")))?;
		let temp = dir.join(format!(
			".{name}.remowt-{:016x}.tmp",
			rand::rng().next_u64()
		));
		let mut file = create_temp(&temp, mode)
			.await
			.map_err(|e| write_failed(format!("creating {temp}: {e}")))?;
		let copy = tokio::spawn(async move {
			let received = tokio::io::copy(&mut from, &mut file).await?;
			file.flush().await?;
			Ok((file, received))
		});
		Ok(FileWrite::new(PendingWrite {
			temp,
			target: path,
			copy: Mutex::new(Some(copy)),
			committed: AtomicBool::new(false),
		}))
	}

	async fn read_file(&self, path: Utf8PathBuf, data: PipeWriter) -> Result<FileRead, Error> {
		if !path.is_absolute() {
			return Err(read_failed(format!("{path} is not absolute")).into());
		}
		let mut file = match tokio::fs::File::open(&path).await {
			Ok(file) => file,
			Err(e) if e.kind() == ErrorKind::NotFound => return Err(Error::NotFound(NotFound {})),
			Err(e) => return Err(read_failed(format!("opening {path}: {e}")).into()),
		};
		let meta = file
			.metadata()
			.await
			.map_err(|e| read_failed(format!("stat {path}: {e}")))?;
		if !meta.is_file() {
			return Err(read_failed(format!("{path} is not a regular file")).into());
		}
		let len = meta.len();
		let mode = metadata_mode(&meta);
		tokio::spawn(async move {
			let mut stream = match data.connect().await {
				Ok(stream) => stream,
				Err(e) => {
					debug!("read_file pipe connect failed for {path}: {e}");
					return;
				}
			};
			match tokio::io::copy(&mut file, &mut stream).await {
				Ok(_) => {
					let _ = stream.shutdown().await;
				}
				Err(e) => {
					debug!("read_file copy failed for {path}: {e}");
					stream.abort(format!("reading {path}: {e}"));
				}
			}
		});
		Ok(FileRead { len, mode })
	}

	async fn stat(&self, path: Utf8PathBuf) -> Result<DirEntry, Error> {
		let meta = match tokio::fs::metadata(&path).await {
			Ok(meta) => meta,
			Err(e) if e.kind() == ErrorKind::NotFound => return Err(Error::NotFound(NotFound {})),
			Err(e) => return Err(read_failed(format!("stat {path}: {e}")).into()),
		};
		let name = path
			.file_name()
			.map(Utf8PathBuf::from)
			.unwrap_or_else(|| path.clone());
		Ok(entry_from_meta(name, &meta))
	}

	async fn list_dir(&self, path: Utf8PathBuf) -> Result<Vec<DirEntry>, Error> {
		let mut dir = match tokio::fs::read_dir(&path).await {
			Ok(dir) => dir,
			Err(e) if e.kind() == ErrorKind::NotFound => return Err(Error::NotFound(NotFound {})),
			Err(e) => return Err(read_failed(format!("reading dir {path}: {e}")).into()),
		};
		let mut out = Vec::new();
		while let Some(entry) = dir
			.next_entry()
			.await
			.map_err(|e| read_failed(format!("reading dir {path}: {e}")))?
		{
			let name = Utf8PathBuf::try_from(entry.file_name())
				.map_err(|_| Error::InvalidUtf8(InvalidUtf8 {}))?;
			let meta = entry
				.metadata()
				.await
				.map_err(|e| read_failed(format!("stat {name}: {e}")))?;
			out.push(entry_from_meta(name, &meta));
		}
		out.sort_by(|a, b| a.name.cmp(&b.name));
		Ok(out)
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
	async fn mktemp_dir_raw(&self, _from: Address) -> Answer<Resource<Utf8PathBuf>> {
		Fs::mktemp_dir_raw(self).await
	}
	async fn temp_dir(&self, _from: Address) -> Answer<TempDir> {
		let (path, dir) = with_path(socket_dir())?;
		Ok(TempDir::new(TempDirHandle {
			resume: ResumeId::new(),
			path,
			_dir: dir,
		}))
	}
	async fn rm_file(&self, _from: Address, path: Utf8PathBuf) -> Answer<()> {
		Fs::rm_file(self, path).await
	}
	async fn write_file(
		&self,
		_from: Address,
		spec: WriteSpec,
		data: PipeReader,
	) -> Answer<FileWrite> {
		Fs::write_file(self, spec, data).await
	}
	async fn read_file(
		&self,
		_from: Address,
		path: Utf8PathBuf,
		data: PipeWriter,
	) -> Answer<FileRead> {
		Fs::read_file(self, path, data).await
	}
	async fn stat(&self, _from: Address, path: Utf8PathBuf) -> Answer<DirEntry> {
		Fs::stat(self, path).await
	}
	async fn list_dir(&self, _from: Address, path: Utf8PathBuf) -> Answer<Vec<DirEntry>> {
		Fs::list_dir(self, path).await
	}
}
