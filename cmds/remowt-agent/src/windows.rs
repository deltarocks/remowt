use std::ffi::{OsString, c_void};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::IntoRawHandle as _;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::service::{self, ServiceArgs, keep_layout, keep_share};
use crate::share::ShareState;
use crate::share_layout::LayoutStore;
use crate::share_watch::os_watcher;
use crate::{LinkEnded, Transport};
use anyhow::{Context as _, Result, bail};
use bifrostlink::Rpc;
use remowt_link_shared::session::{Medium, serve_agent};
use remowt_link_shared::{BifConfig, ConnId};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use tokio::runtime::Builder;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use windows_service::service::{
	ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
	ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
	ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, LocalFree};
use windows_sys::Win32::Security::Authorization::{
	ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

const REOPEN: Duration = Duration::from_millis(500);
const PIPE_ACL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)";
const STOP_WAIT: Duration = Duration::from_secs(30);
const STOP_WAIT_HINT: Duration = Duration::from_secs(10);
const SERVICE_NAME: &str = "remowt-agent";

fn serial_path(name: &str) -> String {
	if name.starts_with(r"\\") {
		name.to_owned()
	} else {
		format!(r"\\.\Global\{name}")
	}
}

fn open_serial(path: &str) -> Result<NamedPipeClient> {
	let file = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.custom_flags(FILE_FLAG_OVERLAPPED)
		.open(path)
		.with_context(|| format!("opening {path}"))?;
	Ok(unsafe { NamedPipeClient::from_raw_handle(file.into_raw_handle()) }?)
}

pub async fn serve_serial(rpc: &Rpc<BifConfig>, name: &str, on_end: LinkEnded) -> Result<()> {
	let path = serial_path(name);
	debug!("serving the link on {path}");
	loop {
		let port = open_serial(&path)?;
		let (reader, writer) = tokio::io::split(port);
		if let Err(e) = serve_agent(rpc, reader, writer, Medium::Serial, &*on_end).await {
			warn!("serial session on {path} failed, opening it again: {e}");
		}
		tokio::time::sleep(REOPEN).await;
	}
}

struct PipeAcl(PSECURITY_DESCRIPTOR);

impl PipeAcl {
	fn new() -> Result<Self> {
		let sddl: Vec<u16> = PIPE_ACL.encode_utf16().chain(Some(0)).collect();
		let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
		let converted = unsafe {
			ConvertStringSecurityDescriptorToSecurityDescriptorW(
				sddl.as_ptr(),
				SDDL_REVISION_1,
				&mut descriptor,
				std::ptr::null_mut(),
			)
		};
		if converted == 0 {
			return Err(std::io::Error::last_os_error()).context("building the pipe's ACL");
		}
		Ok(Self(descriptor))
	}

	fn create(&self, options: &ServerOptions, path: &str) -> Result<NamedPipeServer> {
		let mut attributes = SECURITY_ATTRIBUTES {
			nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
			lpSecurityDescriptor: self.0,
			bInheritHandle: 0,
		};
		unsafe {
			options.create_with_security_attributes_raw(
				path,
				(&mut attributes as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
			)
		}
		.with_context(|| format!("creating {path}"))
	}
}

impl Drop for PipeAcl {
	fn drop(&mut self) {
		unsafe { LocalFree(self.0) };
	}
}

pub async fn serve_pipe(rpc: &Rpc<BifConfig>, name: &str, on_end: LinkEnded) -> Result<()> {
	let path = format!(r"\\.\pipe\{name}");
	let acl = PipeAcl::new()?;
	let mut server = acl.create(
		ServerOptions::new()
			.first_pipe_instance(true)
			.reject_remote_clients(true),
		&path,
	)?;
	debug!("serving the link on {path}");
	let mut current: Option<JoinHandle<()>> = None;
	loop {
		server.connect().await?;
		let connected = server;
		server = acl.create(ServerOptions::new().reject_remote_clients(true), &path)?;
		if let Some(previous) = current.take() {
			debug!("host reconnected, replacing the previous session");
			previous.abort();
			on_end();
		}
		let rpc = rpc.clone();
		let on_end = on_end.clone();
		current = Some(tokio::spawn(async move {
			let (reader, writer) = tokio::io::split(connected);
			if let Err(e) = serve_agent(&rpc, reader, writer, Medium::Connection, &*on_end).await {
				warn!("named pipe session failed: {e}");
			}
		}));
	}
}

fn not_installed(e: &windows_service::Error) -> bool {
	matches!(e, windows_service::Error::Winapi(io) if io.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32))
}

pub fn install_service(args: &ServiceArgs) -> Result<()> {
	let manager = ServiceManager::local_computer(
		None::<&str>,
		ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
	)
	.context("connecting to the service control manager")?;
	let mut launch_arguments: Vec<OsString> = vec!["service".into(), "run".into()];
	launch_arguments.extend(args.to_args());
	let info = ServiceInfo {
		name: SERVICE_NAME.into(),
		display_name: "remowt agent".into(),
		service_type: ServiceType::OWN_PROCESS,
		start_type: ServiceStartType::AutoStart,
		error_control: ServiceErrorControl::Normal,
		executable_path: std::env::current_exe()?,
		launch_arguments,
		dependencies: vec![],
		account_name: None,
		account_password: None,
	};
	let installed = manager
		.create_service(
			&info,
			ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
		)
		.with_context(|| format!("installing the service {SERVICE_NAME}"))?;
	installed.set_description("Serves remowt's link to the VM host")?;
	installed.update_failure_actions(ServiceFailureActions {
		reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
		reboot_msg: None,
		command: None,
		actions: Some(vec![ServiceAction {
			action_type: ServiceActionType::Restart,
			delay: Duration::from_secs(5),
		}]),
	})?;
	installed.set_failure_actions_on_non_crash_failures(true)?;
	installed
		.start::<&str>(&[])
		.context("starting the service")?;
	println!("installed and started the service {SERVICE_NAME}");
	Ok(())
}

pub fn uninstall_service() -> Result<()> {
	let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
		.context("connecting to the service control manager")?;
	let installed = match manager.open_service(
		SERVICE_NAME,
		ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
	) {
		Ok(installed) => installed,
		Err(e) if not_installed(&e) => {
			println!("the service {SERVICE_NAME} is not installed");
			return Ok(());
		}
		Err(e) => return Err(e).context("opening the service"),
	};
	installed.delete().context("removing the service")?;
	if installed.query_status()?.current_state != ServiceState::Stopped {
		installed.stop().context("stopping the service")?;
	}
	let deadline = Instant::now() + STOP_WAIT;
	while installed.query_status()?.current_state != ServiceState::Stopped {
		if Instant::now() > deadline {
			bail!("the service did not stop within {STOP_WAIT:?}");
		}
		std::thread::sleep(Duration::from_millis(200));
	}
	println!("stopped and removed the service {SERVICE_NAME}");
	Ok(())
}

static SERVICE_ARGS: OnceLock<ServiceArgs> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

pub fn run_service(args: ServiceArgs) -> Result<()> {
	let _ = SERVICE_ARGS.set(args);
	service_dispatcher::start(SERVICE_NAME, ffi_service_main)
		.context("running as a service; only the service control manager starts `service run`")?;
	Ok(())
}

fn service_main(_arguments: Vec<OsString>) {
	if let Err(e) = serve_as_service() {
		error!("the service failed: {e:#}");
	}
}

fn serve_as_service() -> Result<()> {
	let args = SERVICE_ARGS.get().context("no service arguments")?.clone();
	let stop = Arc::new(Notify::new());
	let stopping = stop.clone();
	let status = service_control_handler::register(SERVICE_NAME, move |control| match control {
		ServiceControl::Stop | ServiceControl::Shutdown => {
			stopping.notify_one();
			ServiceControlHandlerResult::NoError
		}
		ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
		_ => ServiceControlHandlerResult::NotImplemented,
	})?;
	let report = |state: ServiceState, exit_code: ServiceExitCode| {
		status.set_service_status(ServiceStatus {
			service_type: ServiceType::OWN_PROCESS,
			current_state: state,
			controls_accepted: match state {
				ServiceState::Running => {
					ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
				}
				_ => ServiceControlAccept::empty(),
			},
			exit_code,
			checkpoint: u32::from(state == ServiceState::StopPending),
			wait_hint: match state {
				ServiceState::StopPending => STOP_WAIT_HINT,
				_ => Duration::default(),
			},
			process_id: None,
		})
	};
	report(ServiceState::Running, ServiceExitCode::Win32(0))?;
	let result = serve_until_stopped(args, stop, || {
		if let Err(e) = report(ServiceState::StopPending, ServiceExitCode::Win32(0)) {
			warn!("reporting the stop as pending failed: {e}");
		}
	});
	let exit_code = match &result {
		Ok(()) => ServiceExitCode::Win32(0),
		Err(_) => ServiceExitCode::ServiceSpecific(1),
	};
	report(ServiceState::Stopped, exit_code)?;
	result
}

fn serve_until_stopped(args: ServiceArgs, stop: Arc<Notify>, stopping: impl Fn()) -> Result<()> {
	let transport = match (args.serial.clone(), args.pipe.clone()) {
		(Some(name), _) => Transport::Serial(name),
		(None, Some(name)) => Transport::Pipe(name),
		(None, None) => bail!("the service has neither --serial nor --pipe"),
	};
	let runtime = Builder::new_current_thread().enable_all().build()?;
	let fixed = args.layout();
	let share = match (&fixed, &args.guestfs) {
		(Some(_), _) => args
			.share_server
			.is_some()
			.then(|| ShareState::fixed(args.share_layout())),
		(None, Some(_)) => Some(ShareState::configurable()),
		(None, None) => None,
	};
	let result = runtime.block_on(async {
		let layout = async {
			match (fixed, &args.guestfs) {
				(Some(layout), _) => {
					keep_layout(
						layout,
						share.clone().unwrap_or_else(ShareState::new),
						service::TIMING,
					)
					.await
				}
				(None, Some(program)) => {
					let store = LayoutStore::system();
					let kept = store.load();
					keep_share(
						program.clone(),
						kept,
						share.clone().expect("a configurable share"),
						Some(store),
						service::TIMING,
						os_watcher(),
					)
					.await
				}
				(None, None) => std::future::pending().await,
			}
		};
		info!("the service started");
		tokio::select! {
			served = crate::main_real_agent(ConnId::generate(), transport, true, false, share.clone()) => served,
			_ = stop.notified() => {
				info!("the service is stopping");
				stopping();
				Ok(())
			}
			_ = layout => Ok(()),
		}
	});
	runtime.shutdown_timeout(Duration::from_secs(5));
	result
}
