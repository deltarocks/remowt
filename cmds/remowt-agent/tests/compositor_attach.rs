#![cfg(target_os = "linux")]

use std::os::unix::net::UnixStream;

use display::{DIALOG, HEIGHT, Viewer, WIDTH, answer_later_then_yes, ask_twice, shows};
use session::{Agent, Runtime, spec};
use tokio::runtime::Runtime as Tokio;
use tokio::time::timeout;

#[allow(dead_code)]
mod display;
#[allow(dead_code)]
mod session;

fn attach(tokio: &Tokio, agent: &Agent, name: &str) -> Viewer {
	let (near, far) = UnixStream::pair().expect("pair");
	tokio.block_on(async {
		let remote = agent.rpc.remote(agent.address.clone());
		let (pipe, accept) = remote.pipe("viewer").await.expect("offered");
		let attached = agent.compositor().attach(name.to_owned(), pipe).await;
		attached.expect("attached");
		let accepted = timeout(session::STEP, accept.accept()).await;
		let mut stream = accepted.expect("in time").expect("a stream");
		far.set_nonblocking(true).expect("nonblocking");
		let mut far = tokio::net::UnixStream::from_std(far).expect("adopted");
		tokio::spawn(async move {
			let _ = tokio::io::copy_bidirectional(&mut stream, &mut far).await;
		});
	});
	Viewer::over(near)
}

#[test]
fn two_viewers_see_and_control_one_session() {
	let runtime = Runtime::new();
	let display = runtime.session("one").join("wayland-1");
	unsafe {
		std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
		std::env::set_var("WAYLAND_DISPLAY", &display);
	}
	let tokio = Tokio::new().expect("runtime");
	let agent = tokio.block_on(async {
		let agent = Agent::start(runtime.path()).await;
		let session = agent
			.ensure(spec("one", (WIDTH as u16, HEIGHT as u16)))
			.await;
		assert_eq!(session.display, display);
		agent
	});

	let mut first = attach(&tokio, &agent, "one");
	let mut second = attach(&tokio, &agent, "one");
	for viewer in [&mut first, &mut second] {
		viewer.request(false);
		assert_eq!(viewer.update(), WIDTH * HEIGHT);
	}

	let answers = ask_twice();
	second.wait_until("the second viewer sees the prompt", shows(DIALOG));
	answer_later_then_yes(&mut first);
	assert_eq!(answers.join().expect("prompts"), [2, 1]);
	second.wait_until("the second viewer sees it go", |pixels| {
		!shows(DIALOG)(pixels)
	});

	drop(first);
	let mut third = attach(&tokio, &agent, "one");
	third.request(false);
	assert_eq!(third.update(), WIDTH * HEIGHT);
	second.request(false);
	assert_eq!(second.update(), WIDTH * HEIGHT);
}
