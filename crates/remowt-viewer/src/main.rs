use std::borrow::Cow;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use remowt_ui_prompt::desktop::DesktopPrompter;
use remowt_ui_prompt::{PrependSourcePrompter, Source};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
struct Opts {
	#[arg(help = "Socket of `remowt-agent compositor --windows`")]
	socket: PathBuf,
	#[arg(
		long,
		default_value = "remote",
		help = "Name shown in the titles of the windows"
	)]
	host: String,
}

fn main() -> anyhow::Result<()> {
	remowt_viewer::decoder::serve_if_asked();
	tracing_subscriber::fmt()
		.with_env_filter(EnvFilter::from_default_env())
		.with_writer(std::io::stderr)
		.init();
	let opts = Opts::parse();
	let stream = UnixStream::connect(&opts.socket)
		.with_context(|| format!("connecting to {}", opts.socket.display()))?;
	let prompter = PrependSourcePrompter {
		prompter: DesktopPrompter::default(),
		source: vec![Source(Cow::Owned(opts.host.clone()))],
		message: String::new(),
		details: vec![],
		request: None,
	};
	let decoder = remowt_viewer::decoder::command();
	remowt_viewer::show(stream, &opts.host, prompter, decoder)
}
