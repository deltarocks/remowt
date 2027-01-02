use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tracing::{debug, warn};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
	COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
	CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
	EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
	LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
	ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
	UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::command_line::{command_line, environment_block};
use remowt_link_shared::generated::remowt::pty::{
	OpenFailed, ResizeFailed, ShellEnded, SpawnFailed,
};

use super::{Error, Foreground, ShellSpec};
use crate::subprocess::ExitStatus;
use crate::subprocess::job::Job;

const BUFFER: usize = 64 << 10;
const CLOSE_WAIT: Duration = Duration::from_secs(30);

pub(super) struct Shell {
	pub output: DuplexStream,
	pub input: DuplexStream,
	pub resizer: Arc<Resizer>,
	pub process: Process,
	pub program: String,
}

pub(super) struct Resizer(Mutex<Option<HPCON>>);

impl Resizer {
	pub(super) fn resize<E: From<ResizeFailed> + From<ShellEnded>>(
		&self,
		cols: u16,
		rows: u16,
	) -> Result<(), E> {
		let console = self.0.lock().expect("not poisoned");
		let Some(console) = *console else {
			return Err(ShellEnded {}.into());
		};
		let result = unsafe { ResizePseudoConsole(console, size(cols, rows)) };
		if result < 0 {
			return Err(ResizeFailed {
				message: io::Error::from_raw_os_error(result).to_string(),
			}
			.into());
		}
		Ok(())
	}

	pub(super) fn foreground(&self) -> Foreground {
		Foreground {
			program: None,
			cwd: None,
		}
	}

	fn close(&self) {
		let console = self.0.lock().expect("not poisoned").take();
		if let Some(console) = console {
			unsafe { ClosePseudoConsole(console) };
		}
	}
}

impl Drop for Resizer {
	fn drop(&mut self) {
		self.close();
	}
}

pub(super) struct Process {
	job: Job,
	closed: oneshot::Receiver<u32>,
}

impl Process {
	pub(super) async fn end(self) -> ExitStatus {
		self.job.terminate();
		match tokio::time::timeout(CLOSE_WAIT, self.closed).await {
			Ok(Ok(code)) => ExitStatus::Code(code as i32),
			Ok(Err(_)) => ExitStatus::Unknown,
			Err(_) => {
				warn!("the pseudo console did not close within {CLOSE_WAIT:?}");
				ExitStatus::Unknown
			}
		}
	}
}

fn size(cols: u16, rows: u16) -> COORD {
	let clamp = |n: u16| n.clamp(1, i16::MAX as u16) as i16;
	COORD {
		X: clamp(cols),
		Y: clamp(rows),
	}
}

fn wide(s: &str) -> Vec<u16> {
	s.encode_utf16().chain(Some(0)).collect()
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
	let mut read: HANDLE = null_mut();
	let mut write: HANDLE = null_mut();
	if unsafe { CreatePipe(&mut read, &mut write, null(), 0) } == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(unsafe {
		(
			OwnedHandle::from_raw_handle(read),
			OwnedHandle::from_raw_handle(write),
		)
	})
}

struct AttributeList(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for AttributeList {
	fn drop(&mut self) {
		unsafe { DeleteProcThreadAttributeList(self.0) };
	}
}

struct Created {
	process: OwnedHandle,
	thread: OwnedHandle,
}

fn create_process(
	console: HPCON,
	line: &mut [u16],
	environment: &[u16],
	cwd: Option<&str>,
) -> io::Result<Created> {
	let mut size = 0usize;
	unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
	let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
	let list: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
	if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
		return Err(io::Error::last_os_error());
	}
	let list = AttributeList(list);
	let updated = unsafe {
		UpdateProcThreadAttribute(
			list.0,
			0,
			PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
			console as *const c_void,
			size_of::<HPCON>(),
			null_mut(),
			null(),
		)
	};
	if updated == 0 {
		return Err(io::Error::last_os_error());
	}
	let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
	startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
	startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
	startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
	startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
	startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
	startup.lpAttributeList = list.0;
	let cwd = cwd.map(wide);
	let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
	let created = unsafe {
		CreateProcessW(
			null(),
			line.as_mut_ptr(),
			null(),
			null(),
			0,
			EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
			environment.as_ptr().cast(),
			cwd.as_ref().map_or(null(), |cwd| cwd.as_ptr()),
			&startup.StartupInfo,
			&mut info,
		)
	};
	drop(list);
	drop(storage);
	if created == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(unsafe {
		Created {
			process: OwnedHandle::from_raw_handle(info.hProcess),
			thread: OwnedHandle::from_raw_handle(info.hThread),
		}
	})
}

fn started(created: Created) -> io::Result<(OwnedHandle, Job)> {
	let job = Job::new()?;
	let assigned = job.assign_handle(created.process.as_handle());
	let resumed = assigned.and_then(|()| {
		if unsafe { ResumeThread(created.thread.as_raw_handle()) } == u32::MAX {
			return Err(io::Error::last_os_error());
		}
		Ok(())
	});
	if let Err(e) = resumed {
		unsafe { TerminateProcess(created.process.as_raw_handle(), 1) };
		return Err(e);
	}
	Ok((created.process, job))
}

pub(super) async fn spawn(spec: ShellSpec) -> Result<Shell, Error> {
	let program = spec
		.program
		.unwrap_or_else(|| std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned()));
	let cwd = spec
		.cwd
		.map(String::from)
		.or_else(|| std::env::var("USERPROFILE").ok());
	let base = (!spec.env_clear)
		.then(std::env::vars_os)
		.into_iter()
		.flatten()
		.filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)));
	let set = std::iter::once(("TERM".to_owned(), spec.term))
		.chain(spec.env.into_iter().map(|var| (var.key, var.value)));
	let environment = environment_block(base, set);
	let mut line = wide(&command_line(&program, &spec.args));

	let open = |e: io::Error| {
		Error::OpenFailed(OpenFailed {
			message: e.to_string(),
		})
	};
	let (console_in, input_writer) = pipe().map_err(open)?;
	let (output_reader, console_out) = pipe().map_err(open)?;
	let mut console: HPCON = 0;
	let result = unsafe {
		CreatePseudoConsole(
			size(spec.cols, spec.rows),
			console_in.as_raw_handle(),
			console_out.as_raw_handle(),
			0,
			&mut console,
		)
	};
	if result < 0 {
		return Err(Error::OpenFailed(OpenFailed {
			message: io::Error::from_raw_os_error(result).to_string(),
		}));
	}
	drop(console_in);
	drop(console_out);
	let resizer = Arc::new(Resizer(Mutex::new(Some(console))));

	let spawned = create_process(console, &mut line, &environment, cwd.as_deref())
		.and_then(started)
		.map_err(|e| {
			Error::SpawnFailed(SpawnFailed {
				message: format!("{program}: {e}"),
			})
		});
	let (process, job) = match spawned {
		Ok(spawned) => spawned,
		Err(e) => {
			let reader = File::from(output_reader);
			std::thread::spawn(move || drain(reader, None));
			return Err(e);
		}
	};

	let runtime = Handle::current();
	let (output, output_far) = tokio::io::duplex(BUFFER);
	let (input, input_far) = tokio::io::duplex(BUFFER);
	let reader = File::from(output_reader);
	let writer = File::from(input_writer);
	let (closed_tx, closed) = oneshot::channel();
	std::thread::spawn({
		let runtime = runtime.clone();
		move || drain(reader, Some((runtime, output_far)))
	});
	std::thread::spawn(move || feed(writer, runtime, input_far));
	std::thread::spawn({
		let resizer = resizer.clone();
		move || {
			unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) };
			let mut code = 0u32;
			unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) };
			debug!(code, "the shell exited");
			resizer.close();
			let _ = closed_tx.send(code);
		}
	});
	Ok(Shell {
		output,
		input,
		resizer,
		process: Process { job, closed },
		program,
	})
}

fn drain(mut reader: File, mut sink: Option<(Handle, DuplexStream)>) {
	let mut buffer = vec![0u8; BUFFER];
	loop {
		let n = match reader.read(&mut buffer) {
			Ok(0) | Err(_) => break,
			Ok(n) => n,
		};
		if let Some((runtime, output)) = &mut sink
			&& runtime.block_on(output.write_all(&buffer[..n])).is_err()
		{
			sink = None;
		}
	}
}

fn feed(mut writer: File, runtime: Handle, mut input: DuplexStream) {
	let mut buffer = vec![0u8; BUFFER];
	loop {
		let n = match runtime.block_on(input.read(&mut buffer)) {
			Ok(0) | Err(_) => break,
			Ok(n) => n,
		};
		if writer.write_all(&buffer[..n]).is_err() {
			break;
		}
	}
}
