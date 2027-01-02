use std::fs::Permissions;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tokio::net::UnixListener;

pub const MAX_PATH: usize = if cfg!(any(target_os = "linux", target_os = "android")) {
	107
} else {
	103
};

pub fn private_dir(prefix: &str) -> io::Result<TempDir> {
	let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
	private_dir_in(runtime.as_deref(), prefix)
}

fn private_dir_in(runtime: Option<&Path>, prefix: &str) -> io::Result<TempDir> {
	let mut builder = tempfile::Builder::new();
	builder
		.prefix(prefix)
		.permissions(Permissions::from_mode(0o700));
	if let Some(runtime) = runtime
		&& runtime.is_absolute()
		&& let Ok(dir) = builder.tempdir_in(runtime)
	{
		return Ok(dir);
	}
	builder.tempdir_in(shared_tmp())
}

pub fn shared_tmp() -> PathBuf {
	if cfg!(target_os = "android") {
		std::env::temp_dir()
	} else {
		PathBuf::from("/tmp")
	}
}

pub fn check(path: &Path) -> io::Result<()> {
	let len = path.as_os_str().len();
	if len > MAX_PATH {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			format!(
				"the socket path {} has {len} bytes, more than the {MAX_PATH} that a unix socket can have",
				path.display()
			),
		));
	}
	Ok(())
}

pub fn bind(path: &Path) -> io::Result<UnixListener> {
	check(path)?;
	UnixListener::bind(path)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn mode(dir: &TempDir) -> u32 {
		let meta = std::fs::metadata(dir.path()).expect("exists");
		meta.permissions().mode() & 0o777
	}

	#[test]
	fn directories_are_private_and_in_the_runtime_directory_or_tmp() {
		let runtime = private_dir_in(None, "remowt-test.").expect("created");
		assert_eq!(runtime.path().parent(), Some(Path::new("/tmp")));
		assert_eq!(mode(&runtime), 0o700);

		let inner = private_dir_in(Some(runtime.path()), "remowt-test.").expect("created");
		assert_eq!(inner.path().parent(), Some(runtime.path()));
		assert_eq!(mode(&inner), 0o700);

		for unusable in [Path::new("relative"), &runtime.path().join("missing")] {
			let dir = private_dir_in(Some(unusable), "remowt-test.").expect("created");
			assert_eq!(dir.path().parent(), Some(Path::new("/tmp")));
		}
	}

	#[tokio::test]
	async fn a_path_binds_up_to_the_limit_and_then_is_named_with_its_length() {
		let dir = private_dir("remowt-test.").expect("created");
		let room = MAX_PATH - dir.path().as_os_str().len() - 1;
		bind(&dir.path().join("a".repeat(room))).expect("bound");
		let long = dir.path().join("a".repeat(room + 1));
		let error = bind(&long).expect_err("too long").to_string();
		assert!(error.contains(&long.display().to_string()), "{error}");
		assert!(
			error.contains(&format!("{} bytes", MAX_PATH + 1)),
			"{error}"
		);
	}
}
