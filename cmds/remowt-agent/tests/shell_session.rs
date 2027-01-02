#![cfg(target_os = "linux")]

use std::path::Path;
use std::time::Duration;

use remowt_endpoints::pty::ShellSpec;
use remowt_endpoints::subprocess::{EnvVar, ExitStatus};
use remowt_link_shared::BifConfig;
use remowt_link_shared::generated::remowt::shell_session::service::{Client, Error};
use remowt_link_shared::generated::remowt::shell_session::{
	Attached, Screen, Session, SessionSpec, SizeAt, attached,
};
use remowt_link_shared::pipe::PipeStream;
use session::{Agent, Runtime, STEP, kill};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

#[allow(dead_code)]
mod session;

const LIMIT: u64 = 4 << 20;

fn sh(name: &str, script: &str) -> SessionSpec {
	SessionSpec {
		name: name.to_owned(),
		label: format!("the label of {name}"),
		shell: ShellSpec {
			program: Some("sh".to_owned()),
			args: vec!["-c".to_owned(), script.to_owned()],
			env: vec![],
			env_clear: false,
			cwd: None,
			term: "xterm-256color".to_owned(),
			cols: 80,
			rows: 24,
		},
	}
}

fn sessions(agent: &Agent) -> Client<BifConfig> {
	Client::new(agent.rpc.remote(agent.address.clone()))
}

async fn start(agent: &Agent, spec: SessionSpec) -> Session {
	timeout(STEP, sessions(agent).start(spec))
		.await
		.expect("in time")
		.expect("started")
}

async fn names(agent: &Agent) -> Vec<String> {
	let listed = sessions(agent).list().await.expect("listed");
	listed.into_iter().map(|session| session.name).collect()
}

async fn attach(agent: &Agent, name: &str) -> (Attached, PipeStream) {
	let remote = agent.rpc.remote(agent.address.clone());
	let (tunnel, accept) = remote.pipe("shell").await.expect("offered");
	let attached = timeout(STEP, sessions(agent).attach(name.to_owned(), tunnel))
		.await
		.expect("in time")
		.expect("attached");
	let stream = timeout(STEP, accept.accept())
		.await
		.expect("in time")
		.expect("accepted");
	(attached, stream)
}

async fn until(stream: &mut PipeStream, what: &str) -> Vec<u8> {
	let mut seen = Vec::new();
	let found = timeout(STEP, async {
		while !String::from_utf8_lossy(&seen).contains(what) {
			let mut chunk = vec![0; 64 << 10];
			let n = stream.read(&mut chunk).await.expect("read");
			assert_ne!(n, 0, "ended after {}", String::from_utf8_lossy(&seen));
			seen.extend_from_slice(&chunk[..n]);
		}
	});
	assert!(found.await.is_ok(), "no {what:?} in time");
	seen
}

async fn rest(stream: &mut PipeStream) -> String {
	let mut out = Vec::new();
	timeout(STEP, stream.read_to_end(&mut out))
		.await
		.expect("in time")
		.expect("read");
	String::from_utf8_lossy(&out).into_owned()
}

async fn written(path: &Path) -> String {
	timeout(STEP, async {
		loop {
			if let Ok(text) = std::fs::read_to_string(path)
				&& text.ends_with('\n')
			{
				return text.trim().to_owned();
			}
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("written")
}

fn alive(pid: &str) -> bool {
	std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
		!stat
			.rsplit(')')
			.next()
			.unwrap_or("")
			.trim()
			.starts_with('Z')
	})
}

#[tokio::test]
async fn a_session_outlives_its_agent_and_goes_on_with_the_next() {
	const ECHO: &str =
		"stty -echo; echo ready $$; while read line; do echo \"$line $$ $(stty size)\"; done";
	let runtime = Runtime::new();
	let mut agent = Agent::start(runtime.path()).await;
	let session = start(&agent, sh("one", ECHO)).await;
	assert_eq!(
		(session.name.as_str(), session.program.as_str()),
		("one", "sh")
	);
	assert!(session.attachable);
	assert_eq!(session.label, "the label of one");
	let (attached, mut stream) = attach(&agent, "one").await;
	let replay = attached.replay().await.expect("replay");
	assert_eq!(
		(replay.start, replay.seen, replay.screen.is_none()),
		(0, 0, true)
	);
	let ready = String::from_utf8(until(&mut stream, "ready ").await).expect("utf8");
	let pid = ready
		.trim()
		.strip_prefix("ready ")
		.expect("ready")
		.to_owned();
	attached.resize(100, 30).await.expect("resized");
	stream.write_all(b"first\n").await.expect("write");
	until(&mut stream, &format!("first {pid} 30 100")).await;
	agent.process.kill().await.expect("killed");

	let agent = Agent::start(runtime.path()).await;
	let listed = sessions(&agent).list().await.expect("listed");
	assert_eq!(listed, [session]);
	let (attached, mut stream) = attach(&agent, "one").await;
	let replay = attached.replay().await.expect("replay");
	assert_eq!(replay.start, 0);
	let again = until(&mut stream, "first").await;
	assert!(replay.seen >= again.len() as u64 - 20, "{}", replay.seen);
	let sizes: Vec<(u16, u16)> = replay.sizes.iter().map(|s| (s.cols, s.rows)).collect();
	assert_eq!(sizes, [(80, 24), (100, 30)]);
	stream.write_all(b"second\n").await.expect("write");
	until(&mut stream, &format!("second {pid} 30 100")).await;
}

#[tokio::test]
async fn a_kept_screen_takes_the_place_of_the_output_before_it() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	start(
		&agent,
		sh(
			"one",
			"stty -echo; printf 0123456789; while read line; do printf '<%s>' \"$line\"; done",
		),
	)
	.await;
	let (attached, mut stream) = attach(&agent, "one").await;
	until(&mut stream, "0123456789").await;
	let size = SizeAt {
		at: 6,
		cols: 80,
		rows: 24,
	};
	let screen = Screen {
		size,
		data: b"\x1b[31mscreen".to_vec(),
	};
	attached.keep(screen.clone()).await.expect("kept");
	drop((attached, stream));

	let (attached, mut stream) = attach(&agent, "one").await;
	let replay = attached.replay().await.expect("replay");
	assert_eq!(replay.screen, Some(screen));
	assert_eq!((replay.start, replay.seen), (6, 10));
	stream.write_all(b"new\n").await.expect("write");
	assert_eq!(until(&mut stream, "<new>").await, b"6789<new>");
}

#[tokio::test]
async fn a_program_goes_on_without_a_client_and_the_newest_output_is_kept() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let done = runtime.path().join("done");
	let script = format!(
		"stty -opost; head -c 6000000 /dev/zero | tr '\\0' x; printf 'the end'; echo done > {}; read line",
		done.display()
	);
	start(&agent, sh("one", &script)).await;
	assert_eq!(written(&done).await, "done");
	let (attached, mut stream) = attach(&agent, "one").await;
	let replay = attached.replay().await.expect("replay");
	assert_eq!(replay.start, 6_000_007 - LIMIT);
	assert_eq!(until(&mut stream, "the end").await.len() as u64, LIMIT);
}

#[tokio::test]
async fn a_second_client_takes_over_from_the_first() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	start(&agent, sh("one", "read line; echo \"got $line\"; exit 3")).await;
	let (first, mut old) = attach(&agent, "one").await;
	let (second, mut new) = attach(&agent, "one").await;
	assert_eq!(rest(&mut old).await, "");
	let left = timeout(STEP, first.wait()).await.expect("in time");
	assert!(
		matches!(left, Err(attached::Error::Detached(_))),
		"{left:?}"
	);
	let refused = timeout(STEP, first.resize(10, 10)).await.expect("in time");
	assert!(matches!(refused, Err(attached::Error::Detached(_))));
	new.write_all(b"it\n").await.expect("write");
	assert!(rest(&mut new).await.contains("got it"));
	assert_eq!(second.wait().await.expect("waited"), ExitStatus::Code(3));
	assert!(runtime.emptied().await);
	assert_eq!(names(&agent).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_stopped_session_cleans_up_and_takes_its_background_jobs_along() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let at = |name: &str| runtime.path().join(name);
	let script = format!(
		"nohup sleep 600 > /dev/null 2>&1 & echo $! > {job}; \
		trap 'sleep 0.3; echo bye; echo cleaned > {cleaned}; exit 5' HUP; while :; do sleep 0.1; done",
		job = at("job").display(),
		cleaned = at("cleaned").display()
	);
	start(&agent, sh("one", &script)).await;
	let job = written(&at("job")).await;
	assert!(alive(&job));
	let (attached, mut stream) = attach(&agent, "one").await;
	timeout(STEP, sessions(&agent).stop("one".to_owned()))
		.await
		.expect("in time")
		.expect("stopped");
	assert_eq!(written(&at("cleaned")).await, "cleaned");
	assert!(rest(&mut stream).await.contains("bye"));
	assert_eq!(attached.wait().await.expect("waited"), ExitStatus::Code(5));
	assert!(!alive(&job));
	assert!(runtime.emptied().await);
	sessions(&agent)
		.stop("one".to_owned())
		.await
		.expect("nothing to stop");
	let left = std::fs::read_dir(runtime.path().join("remowt-shell")).expect("base");
	assert_eq!(left.count(), 0);
}

#[tokio::test]
async fn the_shell_ends_with_its_holder() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let at = runtime.path().join("pid");
	start(
		&agent,
		sh(
			"one",
			&format!("echo $$ > {}; exec sleep 600", at.display()),
		),
	)
	.await;
	let pid = written(&at).await;
	for holder in runtime.processes() {
		kill(holder, "-9");
	}
	timeout(STEP, async {
		while alive(&pid) {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the shell outlived its holder");
	assert_eq!(names(&agent).await, Vec::<String>::new());
	start(&agent, sh("one", "read line")).await;
}

#[tokio::test]
async fn the_environment_of_a_session_is_private_and_without_the_agents_own() {
	let runtime = Runtime::new();
	let mut command = Command::new(env!("CARGO_BIN_EXE_remowt-agent"));
	command
		.env("FROM_AGENT", "yes")
		.env("SSH_ASKPASS_REQUIRE", "force");
	let agent = Agent::start_by(command, runtime.path()).await;
	let at = runtime.path().join("env");
	let print = format!("env > {0}.new; mv {0}.new {0}; read line", at.display());
	let secret = EnvVar {
		key: "SECRET".to_owned(),
		value: "hunter2".repeat(15_000),
	};
	let mut spec = sh("one", &print);
	spec.shell.env = vec![secret.clone()];
	start(&agent, spec).await;
	let env = written(&at).await;
	assert!(env.contains(&secret.value) && env.contains("FROM_AGENT=yes"));
	assert!(!env.contains("ASKPASS"), "{env}");
	for pid in runtime.processes() {
		let line = std::fs::read(format!("/proc/{pid}/cmdline")).expect("cmdline");
		assert!(!String::from_utf8_lossy(&line).contains("hunter2"));
	}
	std::fs::remove_file(&at).expect("removed");

	let path = EnvVar {
		key: "PATH".to_owned(),
		value: std::env::var("PATH").expect("PATH"),
	};
	let mut spec = sh("two", &print);
	spec.shell.env = vec![path];
	spec.shell.env_clear = true;
	start(&agent, spec).await;
	assert!(!written(&at).await.contains("FROM_AGENT"));
}

#[tokio::test]
async fn a_session_tells_its_directory_and_has_a_scope_of_its_own() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let sub = runtime.path().join("sub");
	std::fs::create_dir(&sub).expect("created");
	let session = start(
		&agent,
		sh(
			"one",
			&format!("cd {}; echo there; read line", sub.display()),
		),
	)
	.await;
	let (attached, mut stream) = attach(&agent, "one").await;
	until(&mut stream, "there").await;
	let front = attached.foreground().await.expect("asked");
	assert_eq!(front.program.as_deref(), Some("sh"));
	assert_eq!(front.cwd.as_deref().map(AsRef::as_ref), Some(sub.as_path()));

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
async fn what_can_not_start_or_attach_says_why() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	let mut missing = sh("one", "");
	missing.shell.program = Some("/nonexistent/shell".to_owned());
	match sessions(&agent).start(missing).await {
		Err(Error::StartFailed(e)) => {
			assert!(e.message.contains("/nonexistent/shell"), "{}", e.message)
		}
		other => panic!("{other:?}"),
	}
	assert!(runtime.emptied().await);
	let wrong = sessions(&agent).start(sh("../one", "")).await;
	assert!(matches!(wrong, Err(Error::BadSpec(_))), "{wrong:?}");

	start(&agent, sh("one", "read line")).await;
	let taken = sessions(&agent).start(sh("one", "read line")).await;
	assert!(matches!(taken, Err(Error::NameTaken(_))), "{taken:?}");
	let remote = agent.rpc.remote(agent.address.clone());
	let (tunnel, _accept) = remote.pipe("shell").await.expect("offered");
	let refused = sessions(&agent)
		.attach("two".to_owned(), tunnel)
		.await
		.err();
	assert!(matches!(refused, Some(Error::NotRunning(_))), "{refused:?}");
}

#[tokio::test]
async fn a_holder_of_another_version_is_listed_and_can_be_stopped() {
	let runtime = Runtime::new();
	let agent = Agent::start(runtime.path()).await;
	start(&agent, sh("one", "read line")).await;
	let at = runtime.path().join("remowt-shell/one.d/session.json");
	let text = std::fs::read_to_string(&at).expect("announced");
	let text = text.replace("\"version\":1", "\"version\":99,\"later\":true");
	std::fs::write(&at, text).expect("written");
	let listed = sessions(&agent).list().await.expect("listed");
	assert_eq!(listed.len(), 1);
	assert!(!listed[0].attachable);
	let remote = agent.rpc.remote(agent.address.clone());
	let (tunnel, _accept) = remote.pipe("shell").await.expect("offered");
	match sessions(&agent)
		.attach("one".to_owned(), tunnel)
		.await
		.err()
	{
		Some(Error::AttachFailed(e)) => assert!(e.message.contains("version 99"), "{}", e.message),
		other => panic!("{other:?}"),
	}
	sessions(&agent)
		.stop("one".to_owned())
		.await
		.expect("stopped");
	assert!(runtime.emptied().await);
}
