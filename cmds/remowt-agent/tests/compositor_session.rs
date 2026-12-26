#![cfg(target_os = "linux")]

use std::path::Path;

use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use nix::unistd::{getgid, getuid};
use remowt_link_shared::generated::remowt::compositor::service::Error;
use remowt_link_shared::generated::remowt::compositor::{Gpu, Mode, Session};
use remowt_link_shared::window::{
	Command as WindowCommand, Event, Message as _, Role, VERSIONS, send,
};
use session::{Agent, Runtime, STEP, kill, spec};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::time::timeout;

#[allow(dead_code)]
mod session;

const SIZE: (u16, u16) = (640, 480);

fn env<'a>(session: &'a Session, key: &str) -> &'a str {
	let found = session.env.iter().find(|var| var.key == key);
	&found.expect(key).value
}

fn environ(pid: u32) -> Vec<String> {
	let environ = std::fs::read(format!("/proc/{pid}/environ")).expect("environ");
	String::from_utf8_lossy(&environ)
		.split('\0')
		.map(str::to_owned)
		.collect()
}

fn running(runtime: &Runtime, what: &str) -> u32 {
	let is = |pid: &u32| {
		std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| {
			let line = String::from_utf8_lossy(&line).into_owned();
			line.split('\0').take(2).any(|arg| arg.ends_with(what))
		})
	};
	let found: Vec<u32> = runtime.processes().into_iter().filter(is).collect();
	assert_eq!(found.len(), 1, "{what}: {found:?}");
	found[0]
}

#[tokio::test]
async fn ensuring_twice_gives_the_same_session() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let (first, second) = tokio::join!(
		agent.ensure(spec("one", SIZE)),
		agent.ensure(spec("one", (800, 600)))
	);
	assert_eq!(first, second);
	assert_eq!(first.display, runtime.session("one").join("wayland-1"));
	assert_eq!(env(&first, "WAYLAND_DISPLAY"), first.display.as_str());
	assert_eq!(env(&first, "XDG_SESSION_TYPE"), "wayland");
	let before = runtime.processes();
	assert_eq!(before.len(), 3);
	assert_eq!(agent.ensure(spec("one", SIZE)).await, first);
	assert_eq!(runtime.processes(), before);

	let other = agent.ensure(spec("two", SIZE)).await;
	assert_ne!(other.display, first.display);
	let listed = agent.compositor().list().await.expect("listed");
	assert_eq!(listed, [first, other]);
}

#[tokio::test]
async fn a_session_outlives_its_agent() {
	let runtime = Runtime::new();
	let mut agent = Agent::start(runtime.path()).await;
	let first = agent.ensure(spec("one", SIZE)).await;
	let before = runtime.processes();
	agent.rpc.remove_direct(agent.address.clone());
	let ended = timeout(STEP, agent.process.wait()).await;
	ended.expect("the agent exits").expect("waited");

	let mut agent = Agent::start(runtime.path()).await;
	assert_eq!(agent.ensure(spec("one", SIZE)).await, first);
	agent.process.kill().await.expect("killed");

	let agent = Agent::start(runtime.path()).await;
	let status = agent.compositor().status("one".to_owned()).await;
	assert_eq!(status.expect("status"), Some(first));
	assert_eq!(runtime.processes(), before);
}

#[tokio::test]
async fn stopping_ends_the_compositor_and_the_bus() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let compositor = agent.compositor();
	compositor
		.stop("one".to_owned())
		.await
		.expect("nothing to stop");
	for _ in 0..2 {
		agent.ensure(spec("one", SIZE)).await;
		assert_eq!(runtime.processes().len(), 3);
		compositor.stop("one".to_owned()).await.expect("stopped");
		assert!(runtime.emptied().await);
		assert_eq!(
			compositor.status("one".to_owned()).await.expect("status"),
			None
		);
		assert_eq!(compositor.list().await.expect("listed"), []);
		let left = std::fs::read_dir(runtime.path().join("remowt-gui")).expect("base");
		assert_eq!(left.count(), 0);
	}

	let (pipe, _accept) = agent
		.rpc
		.remote(agent.address.clone())
		.pipe("viewer")
		.await
		.expect("offered");
	let refused = compositor.attach("one".to_owned(), pipe).await;
	assert!(matches!(refused, Err(Error::NotRunning(_))), "{refused:?}");
}

#[tokio::test]
async fn the_bus_is_private() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let session = agent.ensure(spec("one", SIZE)).await;
	let address = env(&session, "DBUS_SESSION_BUS_ADDRESS");
	assert!(address.contains(runtime.path().to_str().expect("utf8")));
	assert_ne!(
		Some(address.to_owned()),
		std::env::var("DBUS_SESSION_BUS_ADDRESS").ok()
	);

	let connect = || async {
		zbus::connection::Builder::address(address)
			.expect("address")
			.build()
			.await
			.expect("connected")
	};
	let (first, second) = (connect().await, connect().await);
	first.request_name("rocks.delta.Test").await.expect("owned");
	let names = zbus::fdo::DBusProxy::new(&second).await.expect("proxy");
	let name = "rocks.delta.Test".try_into().expect("a name");
	assert!(names.name_has_owner(name).await.expect("asked"));

	let bus = environ(running(&runtime, "dbus-daemon"));
	assert!(bus.contains(&format!("WAYLAND_DISPLAY={}", session.display)));
	assert!(!bus.iter().any(|var| var.starts_with("DISPLAY=")));
}

fn only_in_etc(passwd: Option<String>) -> Command {
	let (uid, gid) = (getuid(), getgid());
	let mut command = Command::new(env!("CARGO_BIN_EXE_remowt-agent"));
	command.env("XDG_DATA_HOME", "/nonexistent");
	unsafe {
		command.pre_exec(move || {
			unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS)?;
			std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
			std::fs::write("/proc/self/setgroups", "deny")?;
			std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))?;
			for dir in ["/etc", "/run/nscd"] {
				if Path::new(dir).is_dir() {
					let tmpfs = Some("tmpfs");
					mount(tmpfs, dir, tmpfs, MsFlags::empty(), None::<&str>)?;
				}
			}
			if let Some(passwd) = &passwd {
				std::fs::write("/etc/passwd", passwd)?;
			}
			Ok(())
		});
	}
	command
}

#[tokio::test]
async fn a_session_needs_only_its_user_in_etc() {
	let runtime = Runtime::new();
	let passwd = format!("someone:x:{}:0::/:/bin/sh\n", getuid());
	let agent = Agent::start_by(only_in_etc(Some(passwd)), runtime.path()).await;
	let session = agent.ensure(spec("one", SIZE)).await;
	let bus = running(&runtime, "dbus-daemon");
	let etc: Vec<_> = std::fs::read_dir(format!("/proc/{bus}/root/etc"))
		.expect("etc")
		.map(|entry| entry.expect("entry").file_name())
		.collect();
	assert_eq!(etc, ["passwd"]);

	let address = env(&session, "DBUS_SESSION_BUS_ADDRESS");
	let connection = zbus::connection::Builder::address(address)
		.expect("address")
		.build()
		.await
		.expect("connected");
	let name = "rocks.delta.Test";
	connection.request_name(name).await.expect("owned");
}

#[tokio::test]
async fn a_bus_that_refuses_its_user_fails_the_start() {
	let runtime = Runtime::new();
	let agent = Agent::start_by(only_in_etc(None), runtime.path()).await;
	match agent.compositor().ensure(spec("one", SIZE)).await {
		Err(Error::StartFailed(e)) => {
			assert!(e.message.contains("password database"), "{}", e.message);
		}
		other => panic!("{other:?}"),
	}
	assert!(runtime.emptied().await);
}

#[tokio::test]
async fn the_keyboard_comes_from_the_spec() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let mut wanted = spec("one", SIZE);
	wanted.keyboard.layout = Some("us,ru".to_owned());
	wanted.keyboard.options = Some("grp:caps_toggle".to_owned());
	let session = agent.ensure(wanted.clone()).await;
	assert_eq!(session.spec, wanted);
	let given: Vec<String> = environ(running(&runtime, "compositor"))
		.into_iter()
		.filter(|var| var.starts_with("XKB_DEFAULT_"))
		.collect();
	assert_eq!(given.len(), 2);
	assert!(given.contains(&"XKB_DEFAULT_LAYOUT=us,ru".to_owned()));
	assert!(given.contains(&"XKB_DEFAULT_OPTIONS=grp:caps_toggle".to_owned()));
}

#[tokio::test]
async fn a_session_has_a_scope_of_its_own_under_systemd() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let session = agent.ensure(spec("one", SIZE)).await;
	let bus = format!("/run/user/{}/bus", nix::unistd::getuid());
	let systemd = Path::new("/run/systemd/system").is_dir() && Path::new(&bus).exists();
	assert_eq!(session.unit.is_some(), systemd);
	if let Some(unit) = session.unit {
		for pid in runtime.processes() {
			let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup"));
			assert!(cgroup.expect("cgroup").contains(&unit));
		}
	}
}

#[tokio::test]
async fn a_session_ends_as_a_whole_and_can_start_again() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	for victim in ["compositor", "dbus-daemon", "compositor-session"] {
		agent.ensure(spec("one", SIZE)).await;
		kill(running(&runtime, victim), "-9");
		assert!(runtime.emptied().await, "{victim}");
		let status = agent.compositor().status("one".to_owned()).await;
		assert_eq!(status.expect("status"), None);
	}
}

#[tokio::test]
async fn a_session_that_can_not_start_says_why() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let mut wanted = spec("one", SIZE);
	wanted.gpu = Gpu::Node("/dev/dri/no-such-node".into());
	match agent.compositor().ensure(wanted).await {
		Err(Error::StartFailed(e)) => {
			assert!(e.message.contains("no-such-node"), "{}", e.message);
			assert!(e.message.contains("INFO"), "{}", e.message);
			assert!(!e.message.contains(char::is_control), "{:?}", e.message);
		}
		other => panic!("{other:?}"),
	}
	assert!(runtime.emptied().await);

	for wrong in [spec("../one", SIZE), spec("", SIZE), spec("one", (10, 480))] {
		let refused = agent.compositor().ensure(wrong).await;
		assert!(matches!(refused, Err(Error::BadSpec(_))), "{refused:?}");
	}
}

#[tokio::test]
async fn a_session_of_windows_takes_viewers_with_their_role() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let mut wanted = spec("one", SIZE);
	wanted.mode = Mode::Windows;
	assert_eq!(agent.ensure(wanted.clone()).await.spec, wanted);
	let compositor = agent.compositor();
	let remote = agent.rpc.remote(agent.address.clone());
	for role in [Role::Lead, Role::Assist, Role::Watch] {
		let (pipe, accept) = remote.pipe("viewer").await.expect("offered");
		let attached = compositor
			.attach_windows("one".to_owned(), role, pipe)
			.await;
		attached.expect("attached");
		let mut stream = accept.accept().await.expect("a stream");
		let mut hello = Vec::new();
		send(&mut hello, &WindowCommand::Hello(VERSIONS)).expect("encoded");
		stream.write_all(&hello).await.expect("written");
		let mut len = [0; 4];
		for greeting in ["hello", "cursor"] {
			timeout(STEP, stream.read_exact(&mut len))
				.await
				.expect(greeting)
				.expect("read");
			let mut event = vec![0; u32::from_be_bytes(len) as usize];
			stream.read_exact(&mut event).await.expect("read");
			let event = Event::decode(event).expect("decoded");
			assert_eq!(matches!(event, Event::Hello(_)), greeting == "hello");
			assert_eq!(matches!(event, Event::Cursor(_)), greeting == "cursor");
		}
	}

	let (pipe, _accept) = remote.pipe("viewer").await.expect("offered");
	let refused = compositor.attach("one".to_owned(), pipe).await;
	assert!(
		matches!(refused, Err(Error::AttachFailed(_))),
		"{refused:?}"
	);
}
