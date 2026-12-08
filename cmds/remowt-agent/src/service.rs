use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{debug, info, warn};

pub(crate) const RESTART: Duration = Duration::from_secs(10);
const SECRET_ENV: &str = "SBX_GUESTFS_SECRET";

#[derive(clap::Args, Clone, Debug, PartialEq)]
pub(crate) struct ServiceArgs {
	#[arg(
		long,
		required_unless_present = "pipe",
		conflicts_with = "pipe",
		help = "Serve the link on the virtio-serial port \\\\.\\Global\\<name>"
	)]
	pub serial: Option<String>,
	#[arg(long, help = "Serve the link on the named pipe \\\\.\\pipe\\<name>")]
	pub pipe: Option<String>,
	#[arg(long, help = "Append the service's log to this file")]
	pub log: Option<PathBuf>,
	#[arg(
		long,
		requires_all = ["layout_root", "layout_backing"],
		help = "sbx-guestfs.exe, kept running as `watch --apply` with the layout below: it makes the bind links when the service starts and again when an owned directory is deleted"
	)]
	pub guestfs: Option<PathBuf>,
	#[arg(long, requires = "guestfs")]
	pub layout_root: Option<PathBuf>,
	#[arg(long, requires = "guestfs")]
	pub layout_backing: Option<PathBuf>,
	#[arg(
		long,
		requires = "guestfs",
		help = "An owned directory; one name per flag"
	)]
	pub layout_owned: Vec<String>,
	#[arg(
		long,
		requires_all = ["guestfs", "share_name", "share_user"],
		help = "Map the SMB share of this server in the service's session before making the bind links, once the share's secret reaches the service"
	)]
	pub share_server: Option<String>,
	#[arg(long, requires = "share_server")]
	pub share_name: Option<String>,
	#[arg(long, requires = "share_server")]
	pub share_port: Option<u16>,
	#[arg(long, requires = "share_server")]
	pub share_user: Option<String>,
}

fn push(out: &mut Vec<OsString>, name: &str, value: impl AsRef<OsStr>) {
	let mut arg = OsString::from(format!("--{name}="));
	arg.push(value);
	out.push(arg);
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Layout {
	pub program: PathBuf,
	pub map: Option<Vec<OsString>>,
	pub watch: Vec<OsString>,
}

impl ServiceArgs {
	pub(crate) fn to_args(&self) -> Vec<OsString> {
		let mut out = Vec::new();
		let mut flag = |name: &str, value: Option<&OsStr>| {
			if let Some(value) = value {
				push(&mut out, name, value);
			}
		};
		flag("serial", self.serial.as_deref().map(OsStr::new));
		flag("pipe", self.pipe.as_deref().map(OsStr::new));
		flag("log", self.log.as_deref().map(Path::as_os_str));
		flag("guestfs", self.guestfs.as_deref().map(Path::as_os_str));
		flag(
			"layout-root",
			self.layout_root.as_deref().map(Path::as_os_str),
		);
		flag(
			"layout-backing",
			self.layout_backing.as_deref().map(Path::as_os_str),
		);
		for owned in &self.layout_owned {
			flag("layout-owned", Some(OsStr::new(owned)));
		}
		flag("share-server", self.share_server.as_deref().map(OsStr::new));
		flag("share-name", self.share_name.as_deref().map(OsStr::new));
		let port = self.share_port.map(|p| p.to_string());
		flag("share-port", port.as_deref().map(OsStr::new));
		flag("share-user", self.share_user.as_deref().map(OsStr::new));
		out
	}

	pub(crate) fn layout(&self) -> Option<Layout> {
		let program = self.guestfs.clone()?;
		let mut watch: Vec<OsString> = vec!["watch".into(), "--apply".into()];
		if let Some(root) = &self.layout_root {
			push(&mut watch, "root", root);
		}
		if let Some(backing) = &self.layout_backing {
			push(&mut watch, "backing", backing);
		}
		for owned in &self.layout_owned {
			push(&mut watch, "owned", owned);
		}
		let map = self.share_server.as_ref().map(|server| {
			let mut map: Vec<OsString> = vec!["map".into()];
			push(&mut map, "server", server);
			if let Some(share) = &self.share_name {
				push(&mut map, "share", share);
			}
			if let Some(port) = self.share_port {
				push(&mut map, "port", port.to_string());
			}
			if let Some(user) = &self.share_user {
				push(&mut map, "user", user);
			}
			map
		});
		Some(Layout {
			program,
			map,
			watch,
		})
	}
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub(crate) enum GuestfsEvent {
	Applied { api: String },
	Changed { kind: String, paths: Vec<PathBuf> },
	Remade { dir: PathBuf },
	Error { message: String },
}

fn log_output(program: &Path, line: &str) {
	match serde_json::from_str::<GuestfsEvent>(line) {
		Ok(GuestfsEvent::Applied { api }) => info!(api = %api, "sbx-guestfs made the bind links"),
		Ok(GuestfsEvent::Changed { kind, paths }) => {
			debug!(kind = %kind, ?paths, "an owned directory changed")
		}
		Ok(GuestfsEvent::Remade { dir }) => warn!(
			dir = %dir.display(),
			"sbx-guestfs made an owned directory again; changes made meanwhile were not reported"
		),
		Ok(GuestfsEvent::Error { message }) => {
			warn!(message = %message, "sbx-guestfs reported an error")
		}
		Err(_) => info!("{}: {line}", program.display()),
	}
}

async fn relay(stream: Option<impl AsyncRead + Unpin>, program: &Path, errors: bool) {
	let Some(stream) = stream else {
		return;
	};
	let mut lines = BufReader::new(stream).lines();
	while let Ok(Some(line)) = lines.next_line().await {
		if errors {
			warn!("{}: {line}", program.display());
		} else {
			log_output(program, &line);
		}
	}
}

async fn mapped(program: &Path, args: &[OsString], secret: &str) -> bool {
	let output = Command::new(program)
		.args(args)
		.env(SECRET_ENV, secret)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.output()
		.await;
	match output {
		Ok(output) => {
			for line in String::from_utf8_lossy(&output.stdout).lines() {
				log_output(program, line);
			}
			for line in String::from_utf8_lossy(&output.stderr).lines() {
				warn!("{}: {line}", program.display());
			}
			if !output.status.success() {
				warn!("mapping the share failed ({})", output.status);
			}
			output.status.success()
		}
		Err(e) => {
			warn!("starting {} failed: {e}", program.display());
			false
		}
	}
}

pub(crate) async fn keep_layout(
	layout: Layout,
	mut secret: watch::Receiver<Option<String>>,
	restart: Duration,
) {
	if let Some(map) = &layout.map {
		info!("waiting for the share's secret to map it");
		loop {
			let current = secret
				.wait_for(Option::is_some)
				.await
				.map(|current| current.clone().unwrap_or_default());
			let Ok(current) = current else {
				warn!("the share's secret can no longer arrive; the bind links stay unmade");
				return std::future::pending().await;
			};
			if mapped(&layout.program, map, &current).await {
				info!("mapped the share");
				break;
			}
			sleep(restart).await;
		}
	}
	supervise(layout.program, layout.watch, restart).await
}

pub(crate) async fn supervise(program: PathBuf, args: Vec<OsString>, restart: Duration) {
	#[cfg(windows)]
	let job = remowt_endpoints::subprocess::job::Job::new()
		.inspect_err(|e| warn!("no job object for {}: {e}", program.display()))
		.ok();
	loop {
		let spawned = Command::new(&program)
			.args(&args)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.spawn();
		match spawned {
			Ok(mut child) => {
				#[cfg(windows)]
				if let Some(job) = &job
					&& let Err(e) = job.assign(&child)
				{
					warn!("{} runs outside the job object: {e}", program.display());
				}
				let stdout = child.stdout.take();
				let stderr = child.stderr.take();
				let (status, (), ()) = tokio::join!(
					child.wait(),
					relay(stdout, &program, false),
					relay(stderr, &program, true)
				);
				warn!(
					"{} ended ({status:?}), starting it again in {restart:?}",
					program.display()
				);
			}
			Err(e) => warn!(
				"starting {} failed, trying again in {restart:?}: {e}",
				program.display()
			),
		}
		sleep(restart).await;
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use std::os::unix::fs::PermissionsExt as _;

	use clap::Parser;
	use tokio::time::timeout;

	use super::*;

	#[derive(Parser)]
	struct Cli {
		#[command(flatten)]
		args: ServiceArgs,
	}

	fn parse(args: &[&str]) -> Result<ServiceArgs, clap::Error> {
		Cli::try_parse_from(std::iter::once("service").chain(args.iter().copied())).map(|c| c.args)
	}

	fn strings(args: &[OsString]) -> Vec<&str> {
		args.iter().map(|a| a.to_str().expect("utf-8")).collect()
	}

	#[test]
	fn the_arguments_survive_the_service_command_line() {
		let args = parse(&[
			"--serial",
			"org.remowt.agent",
			"--log",
			r"C:\Windows\Temp\remowt agent.log",
			"--guestfs",
			r"C:\sbx\sbx-guestfs.exe",
			"--layout-root",
			r"D:\ws\project",
			"--layout-backing=-backing",
			"--layout-owned",
			"target",
			"--layout-owned",
			"a,b",
			"--share-server",
			"10.0.2.2",
			"--share-name",
			"ws",
			"--share-port",
			"4450",
			"--share-user",
			"vm",
		])
		.expect("parsed");
		let again =
			Cli::try_parse_from(std::iter::once(OsString::from("service")).chain(args.to_args()))
				.expect("parsed again")
				.args;
		assert_eq!(again, args);
		let layout = args.layout().expect("a layout");
		assert_eq!(layout.program, PathBuf::from(r"C:\sbx\sbx-guestfs.exe"));
		assert_eq!(
			strings(&layout.watch),
			[
				"watch",
				"--apply",
				r"--root=D:\ws\project",
				"--backing=-backing",
				"--owned=target",
				"--owned=a,b",
			]
		);
		assert_eq!(
			strings(layout.map.as_deref().expect("a share")),
			[
				"map",
				"--server=10.0.2.2",
				"--share=ws",
				"--port=4450",
				"--user=vm"
			]
		);
		assert_eq!(parse(&["--pipe", "remowt"]).expect("parsed").layout(), None);
	}

	#[test]
	fn the_arguments_need_one_transport_and_a_whole_layout() {
		let layout = [
			"--guestfs",
			"g",
			"--layout-root",
			"r",
			"--layout-backing",
			"b",
		];
		let with = |extra: &[&'static str]| {
			let mut args = vec!["--pipe", "p"];
			args.extend(layout);
			args.extend(extra);
			parse(&args)
		};
		assert!(parse(&[]).is_err());
		assert!(parse(&["--serial", "a", "--pipe", "b"]).is_err());
		assert!(parse(&["--pipe", "b", "--layout-root", "r", "--layout-backing", "b"]).is_err());
		assert!(parse(&["--pipe", "b", "--guestfs", "g", "--layout-root", "r"]).is_err());
		assert!(
			parse(&[
				"--pipe",
				"b",
				"--share-server",
				"s",
				"--share-name",
				"n",
				"--share-user",
				"u"
			])
			.is_err()
		);
		assert!(with(&["--share-server", "s", "--share-name", "n"]).is_err());
		assert!(with(&["--share-name", "n"]).is_err());
		assert!(with(&["--layout-local", "l"]).is_err());
		assert!(with(&[]).is_ok());
		assert!(
			with(&[
				"--share-server",
				"s",
				"--share-name",
				"n",
				"--share-user",
				"u"
			])
			.is_ok()
		);
	}

	#[test]
	fn sbx_guestfs_events_are_read() {
		let event = |line: &str| serde_json::from_str::<GuestfsEvent>(line).ok();
		assert_eq!(
			event(r#"{"event":"applied","api":"CreateBindLink"}"#),
			Some(GuestfsEvent::Applied {
				api: "CreateBindLink".to_owned()
			})
		);
		assert_eq!(
			event(r#"{"event":"changed","kind":"create","paths":["D:\\ws\\p\\target\\x"]}"#),
			Some(GuestfsEvent::Changed {
				kind: "create".to_owned(),
				paths: vec![PathBuf::from(r"D:\ws\p\target\x")]
			})
		);
		assert_eq!(
			event(r#"{"event":"remade","dir":"D:\\ws\\p\\target"}"#),
			Some(GuestfsEvent::Remade {
				dir: PathBuf::from(r"D:\ws\p\target")
			})
		);
		assert_eq!(
			event(r#"{"event":"error","message":"no"}"#),
			Some(GuestfsEvent::Error {
				message: "no".to_owned()
			})
		);
		assert_eq!(event(r#"{"mapped":"Z:"}"#), None);
	}

	fn script(dir: &Path, body: &str) -> PathBuf {
		let path = dir.join("fake-guestfs");
		std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write");
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
		path
	}

	fn runs(path: &Path) -> Vec<String> {
		std::fs::read_to_string(path)
			.unwrap_or_default()
			.lines()
			.map(str::to_owned)
			.collect()
	}

	async fn until_runs(path: &Path, count: usize) {
		timeout(Duration::from_secs(10), async {
			while runs(path).len() < count {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the program ran");
	}

	#[tokio::test]
	async fn the_supervisor_starts_the_program_again_when_it_ends() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let program = script(
			dir.path(),
			&format!("echo \"$@\" >> {}; echo applied; exit 1", log.display()),
		);
		let args = vec![OsString::from("watch"), OsString::from("--apply")];
		let _ = timeout(
			Duration::from_secs(2),
			supervise(program, args, Duration::from_millis(100)),
		)
		.await;
		let lines = runs(&log);
		assert!(lines.len() >= 2, "{lines:?}");
		assert!(lines.iter().all(|l| *l == "watch --apply"), "{lines:?}");
	}

	#[tokio::test]
	async fn the_program_dies_with_its_supervisor() {
		let dir = tempfile::tempdir().expect("tempdir");
		let pid_file = dir.path().join("pid");
		let program = script(
			dir.path(),
			&format!("echo $$ > {}; exec sleep 600", pid_file.display()),
		);
		let task = tokio::spawn(supervise(program, vec![], RESTART));
		let pid: u32 = timeout(Duration::from_secs(10), async {
			loop {
				if let Ok(text) = std::fs::read_to_string(&pid_file)
					&& let Ok(pid) = text.trim().parse()
				{
					return pid;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the program started");
		task.abort();
		let _ = task.await;
		let gone = timeout(Duration::from_secs(10), async {
			loop {
				let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
				let running = stat
					.rsplit_once(')')
					.is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'));
				if !running {
					return;
				}
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await;
		assert!(
			gone.is_ok(),
			"the supervised program outlived its supervisor"
		);
	}

	fn sharing(program: PathBuf) -> Layout {
		Layout {
			program,
			map: Some(vec!["map".into(), "--server=s".into(), "--user=u".into()]),
			watch: vec!["watch".into(), "--apply".into()],
		}
	}

	#[tokio::test]
	async fn the_share_is_mapped_with_the_secret_before_the_links() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let failed_once = dir.path().join("failed-once");
		let program = script(
			dir.path(),
			&format!(
				"echo \"$* secret=$SBX_GUESTFS_SECRET\" >> {log}\nif [ \"$1\" = map ] && [ ! -e {flag} ]; then touch {flag}; exit 1; fi\n[ \"$1\" = watch ] && exec sleep 600\necho '{{\"mapped\":\"Z:\"}}'",
				log = log.display(),
				flag = failed_once.display(),
			),
		);
		let (secret, slot) = watch::channel(None);
		let task = tokio::spawn(keep_layout(
			sharing(program),
			slot,
			Duration::from_millis(100),
		));
		sleep(Duration::from_millis(300)).await;
		assert_eq!(
			runs(&log),
			Vec::<String>::new(),
			"ran before the secret came"
		);
		secret.send_replace(Some("hunter2".to_owned()));
		until_runs(&log, 3).await;
		task.abort();
		let _ = task.await;
		assert_eq!(
			runs(&log),
			[
				"map --server=s --user=u secret=hunter2",
				"map --server=s --user=u secret=hunter2",
				"watch --apply secret=",
			]
		);
	}

	#[tokio::test]
	async fn without_a_share_the_links_are_made_at_once() {
		let dir = tempfile::tempdir().expect("tempdir");
		let log = dir.path().join("runs");
		let program = script(
			dir.path(),
			&format!("echo \"$*\" >> {}; exec sleep 600", log.display()),
		);
		let mut layout = sharing(program);
		layout.map = None;
		let (_secret, slot) = watch::channel(None);
		let task = tokio::spawn(keep_layout(layout, slot, RESTART));
		until_runs(&log, 1).await;
		task.abort();
		let _ = task.await;
		assert_eq!(runs(&log), ["watch --apply"]);
	}
}
