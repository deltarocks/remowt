#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
	use std::time::Duration;

	use tokio::net::windows::named_pipe::ClientOptions;

	let name = std::env::args()
		.nth(1)
		.ok_or_else(|| std::io::Error::other("usage: pipe_relay <pipe name>"))?;
	let path = format!(r"\\.\pipe\{name}");
	let mut tries = 0;
	let pipe = loop {
		match ClientOptions::new().open(&path) {
			Ok(pipe) => break pipe,
			Err(e) if tries < 100 => {
				tries += 1;
				eprintln!("{path}: {e}, trying again");
				tokio::time::sleep(Duration::from_millis(300)).await;
			}
			Err(e) => return Err(e),
		}
	};
	let (mut from_pipe, mut to_pipe) = tokio::io::split(pipe);
	let mut stdin = tokio::io::stdin();
	let mut stdout = tokio::io::stdout();
	tokio::select! {
		copied = tokio::io::copy(&mut stdin, &mut to_pipe) => copied.map(|_| ()),
		copied = tokio::io::copy(&mut from_pipe, &mut stdout) => copied.map(|_| ()),
	}
}

#[cfg(not(windows))]
fn main() {
	eprintln!("pipe_relay runs on Windows");
	std::process::exit(1);
}
