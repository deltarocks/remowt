use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tracing::{debug, warn};

pub(crate) struct WatchEnd {
	pub completions: u64,
	pub error: io::Error,
}

pub(crate) type ShareWatcher = Arc<
	dyn Fn(PathBuf, watch::Receiver<bool>) -> Pin<Box<dyn Future<Output = WatchEnd> + Send>>
		+ Send
		+ Sync,
>;

const CLOSE_BOUND: Duration = Duration::from_secs(5);

pub(crate) struct ShareWatch {
	stop: watch::Sender<bool>,
	task: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl ShareWatch {
	pub(crate) fn open(path: PathBuf, retry: Duration, watcher: ShareWatcher) -> Self {
		let (stop, stopped) = watch::channel(false);
		Self {
			stop,
			task: Box::pin(keep_watching_share(path, retry, watcher, stopped)),
		}
	}

	pub(crate) async fn ended(&mut self) {
		self.task.as_mut().await;
	}

	pub(crate) async fn close(mut self) {
		self.stop.send_replace(true);
		if timeout(CLOSE_BOUND, self.task.as_mut()).await.is_err() {
			warn!(
				"the change watch on the share did not close within {CLOSE_BOUND:?}, dropping it"
			);
		}
	}
}

async fn keep_watching_share(
	path: PathBuf,
	retry: Duration,
	watcher: ShareWatcher,
	mut stop: watch::Receiver<bool>,
) {
	loop {
		let end = watcher(path.clone(), stop.clone()).await;
		if *stop.borrow() {
			debug!(path = %path.display(), completions = end.completions, "closed the change watch on the share");
			return;
		}
		debug!(
			path = %path.display(),
			completions = end.completions,
			error = %end.error,
			"the change watch on the share ended, opening it again in {retry:?}"
		);
		tokio::select! {
			() = sleep(retry) => {}
			_ = stop.wait_for(|stopped| *stopped) => return,
		}
	}
}

#[cfg(not(windows))]
pub(crate) fn os_watcher() -> ShareWatcher {
	Arc::new(|_, mut stop| {
		Box::pin(async move {
			let _ = stop.wait_for(|stopped| *stopped).await;
			WatchEnd {
				completions: 0,
				error: io::Error::new(io::ErrorKind::Interrupted, "stopped"),
			}
		})
	})
}

#[cfg(windows)]
pub(crate) fn os_watcher() -> ShareWatcher {
	Arc::new(|path, stop| Box::pin(windows::watch(path, stop)))
}

#[cfg(windows)]
mod windows {
	use std::io;
	use std::os::windows::ffi::OsStrExt as _;
	use std::path::{Path, PathBuf};
	use std::ptr::{null, null_mut};
	use std::sync::Arc;

	use tokio::sync::watch;
	use tracing::debug;
	use windows_sys::Win32::Foundation::{
		CloseHandle, ERROR_NOTIFY_ENUM_DIR, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
	};
	use windows_sys::Win32::Storage::FileSystem::{
		CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
		FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
		FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
		FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
	};
	use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
	use windows_sys::Win32::System::Threading::{
		CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
	};

	use super::WatchEnd;

	const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
		| FILE_NOTIFY_CHANGE_DIR_NAME
		| FILE_NOTIFY_CHANGE_ATTRIBUTES
		| FILE_NOTIFY_CHANGE_SIZE
		| FILE_NOTIFY_CHANGE_LAST_WRITE
		| FILE_NOTIFY_CHANGE_CREATION;

	const BUFFER_WORDS: usize = 64 * 1024 / 4;

	struct Owned(HANDLE);

	unsafe impl Send for Owned {}
	unsafe impl Sync for Owned {}

	impl Drop for Owned {
		fn drop(&mut self) {
			unsafe { CloseHandle(self.0) };
		}
	}

	fn event() -> io::Result<Owned> {
		let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
		if handle.is_null() {
			Err(io::Error::last_os_error())
		} else {
			Ok(Owned(handle))
		}
	}

	struct StopOnDrop(Arc<Owned>);

	impl Drop for StopOnDrop {
		fn drop(&mut self) {
			unsafe { SetEvent(self.0.0) };
		}
	}

	pub(super) async fn watch(path: PathBuf, mut stopping: watch::Receiver<bool>) -> WatchEnd {
		let stop = match event() {
			Ok(stop) => Arc::new(stop),
			Err(error) => {
				return WatchEnd {
					completions: 0,
					error,
				};
			}
		};
		let _stop = StopOnDrop(Arc::clone(&stop));
		let signal = Arc::clone(&stop);
		let mut thread = tokio::task::spawn_blocking(move || watch_blocking(&path, &stop));
		let joined = tokio::select! {
			joined = &mut thread => joined,
			() = async { let _ = stopping.wait_for(|stopped| *stopped).await; } => {
				unsafe { SetEvent(signal.0) };
				thread.await
			}
		};
		match joined {
			Ok(end) => end,
			Err(e) => WatchEnd {
				completions: 0,
				error: io::Error::other(e),
			},
		}
	}

	fn watch_blocking(path: &Path, stop: &Owned) -> WatchEnd {
		let mut completions = 0;
		let error = match watch_until_error(path, stop, &mut completions) {
			Ok(never) => match never {},
			Err(error) => error,
		};
		WatchEnd { completions, error }
	}

	fn watch_until_error(
		path: &Path,
		stop: &Owned,
		completions: &mut u64,
	) -> io::Result<std::convert::Infallible> {
		let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
		let dir = unsafe {
			CreateFileW(
				wide.as_ptr(),
				FILE_LIST_DIRECTORY,
				FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
				null(),
				OPEN_EXISTING,
				FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
				null_mut(),
			)
		};
		if dir == INVALID_HANDLE_VALUE {
			return Err(io::Error::last_os_error());
		}
		let dir = Owned(dir);
		let done = event()?;
		let mut buffer = vec![0u32; BUFFER_WORDS];
		debug!(path = %path.display(), "watching the share for changes the host reports");
		loop {
			let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
			overlapped.hEvent = done.0;
			unsafe { ResetEvent(done.0) };
			let armed = unsafe {
				ReadDirectoryChangesW(
					dir.0,
					buffer.as_mut_ptr().cast(),
					(BUFFER_WORDS * 4) as u32,
					1,
					FILTER,
					null_mut(),
					&mut overlapped,
					None,
				)
			};
			if armed == 0 {
				return Err(io::Error::last_os_error());
			}
			let handles = [done.0, stop.0];
			let woke = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
			if woke != WAIT_OBJECT_0 {
				let error = if woke == WAIT_OBJECT_0 + 1 {
					io::Error::new(io::ErrorKind::Interrupted, "stopped")
				} else {
					io::Error::last_os_error()
				};
				let mut moved = 0;
				unsafe {
					CancelIoEx(dir.0, &overlapped);
					GetOverlappedResult(dir.0, &overlapped, &mut moved, 1);
				}
				return Err(error);
			}
			let mut moved = 0;
			if unsafe { GetOverlappedResult(dir.0, &overlapped, &mut moved, 0) } == 0 {
				let error = io::Error::last_os_error();
				if error.raw_os_error() != Some(ERROR_NOTIFY_ENUM_DIR as i32) {
					return Err(error);
				}
			}
			*completions += 1;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Mutex;
	use std::sync::atomic::{AtomicUsize, Ordering};

	use super::*;

	fn failing(opens: Arc<Mutex<Vec<PathBuf>>>) -> ShareWatcher {
		Arc::new(move |path, _| {
			opens.lock().unwrap().push(path);
			Box::pin(async {
				WatchEnd {
					completions: 3,
					error: io::Error::from_raw_os_error(64),
				}
			})
		})
	}

	fn live(opens: Arc<AtomicUsize>, closed: Arc<AtomicUsize>) -> ShareWatcher {
		Arc::new(move |_, mut stop| {
			opens.fetch_add(1, Ordering::SeqCst);
			let closed = closed.clone();
			Box::pin(async move {
				let _ = stop.wait_for(|stopped| *stopped).await;
				closed.fetch_add(1, Ordering::SeqCst);
				WatchEnd {
					completions: 0,
					error: io::Error::new(io::ErrorKind::Interrupted, "stopped"),
				}
			})
		})
	}

	#[tokio::test]
	async fn a_watch_that_ends_is_opened_again_after_the_retry() {
		let opens = Arc::new(Mutex::new(Vec::new()));
		let mut open = ShareWatch::open(
			PathBuf::from(r"\\s\share"),
			Duration::from_millis(100),
			failing(opens.clone()),
		);
		assert!(
			timeout(Duration::from_millis(350), open.ended())
				.await
				.is_err()
		);
		let opens = opens.lock().unwrap();
		assert!((3..=5).contains(&opens.len()), "{}", opens.len());
		assert!(opens.iter().all(|p| p == &PathBuf::from(r"\\s\share")));
	}

	#[tokio::test]
	async fn a_live_watch_is_opened_once_and_close_waits_for_it_to_end() {
		let (opens, closed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
		let mut open = ShareWatch::open(
			PathBuf::from("b"),
			Duration::from_millis(10),
			live(opens.clone(), closed.clone()),
		);
		assert!(
			timeout(Duration::from_millis(200), open.ended())
				.await
				.is_err()
		);
		assert_eq!(opens.load(Ordering::SeqCst), 1);
		assert_eq!(closed.load(Ordering::SeqCst), 0);
		open.close().await;
		assert_eq!(opens.load(Ordering::SeqCst), 1);
		assert_eq!(
			closed.load(Ordering::SeqCst),
			1,
			"close returned before the watch ended"
		);
	}

	#[tokio::test]
	async fn a_watch_closed_while_it_waits_to_open_again_is_not_opened() {
		let opens = Arc::new(Mutex::new(Vec::new()));
		let mut open = ShareWatch::open(
			PathBuf::from("b"),
			Duration::from_secs(60),
			failing(opens.clone()),
		);
		assert!(
			timeout(Duration::from_millis(100), open.ended())
				.await
				.is_err()
		);
		timeout(Duration::from_secs(1), open.close())
			.await
			.expect("closed without waiting for the retry");
		assert_eq!(opens.lock().unwrap().len(), 1);
	}
}
