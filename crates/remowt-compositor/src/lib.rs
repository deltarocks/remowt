use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::Context as _;
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::calloop::channel::{Channel, Event as ChannelEvent, channel};
use tracing::info;

use crate::gpu::Gpu;
use crate::state::State;

mod amdgpu;
mod constraint;
mod decorations;
mod gpu;
mod handlers;
mod icons;
mod input;
mod keymap;
mod link;
mod motion;
mod renderer;
mod rfb;
mod sharing;
mod socket;
mod state;
mod stream;
mod toplevel_icon;
mod windows;

#[derive(clap::Args)]
#[command(group = clap::ArgGroup::new("show").required(true))]
pub struct Opts {
	#[arg(
		long,
		group = "show",
		help = "Unix socket to serve one screen with all windows on, over VNC. Its owner has full control"
	)]
	vnc: Option<PathBuf>,
	#[arg(
		long,
		group = "show",
		help = "Unix socket to serve each window of its own on, for remowt-viewer. Its owner has full control"
	)]
	windows: Option<PathBuf>,
	#[arg(long, default_value = "1280x800", value_parser = parse_size)]
	size: (u16, u16),
	#[arg(
		long,
		default_value = "auto",
		help = "What applications draw with: a device as /dev/dri/renderD128, none, or auto for the first AMD card, if there is one"
	)]
	gpu: Gpu,
	#[arg(
		last = true,
		help = "Program to run in the compositor, which ends with it"
	)]
	command: Vec<OsString>,
}

const RUNTIME_DIR: &str = "XDG_RUNTIME_DIR";

fn parse_size(size: &str) -> Result<(u16, u16), String> {
	size.split_once('x')
		.and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
		.filter(|(w, h)| (64..=8192).contains(w) && (64..=8192).contains(h))
		.ok_or_else(|| "expected <width>x<height>, each from 64 to 8192".to_owned())
}

fn watch<T: 'static>(
	event_loop: &EventLoop<'static, State>,
	events: Channel<T>,
	mut handle: impl FnMut(&mut State, T) + 'static,
) -> anyhow::Result<()> {
	event_loop
		.handle()
		.insert_source(events, move |event, _, state| {
			if let ChannelEvent::Msg(event) = event {
				handle(state, event);
			}
		})
		.map_err(|e| anyhow::anyhow!("watching the viewers: {e}"))?;
	Ok(())
}

/// Puts the display's socket next to the one of the viewers where the machine has no directory for
/// it, as without logind. Applications then need its whole path.
fn own_runtime_directory(opts: &Opts) -> Option<PathBuf> {
	if std::env::var_os(RUNTIME_DIR).is_some() {
		return None;
	}
	let socket = opts.windows.as_ref().or(opts.vnc.as_ref())?;
	let directory = std::path::absolute(socket).ok()?.parent()?.to_owned();
	// SAFETY: this is the first thing that the process does, so that it has no other threads.
	unsafe { std::env::set_var(RUNTIME_DIR, &directory) };
	Some(directory)
}

pub fn run(opts: &Opts) -> anyhow::Result<()> {
	let own_directory = own_runtime_directory(opts);
	let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
	let icons = if opts.windows.is_some() {
		let (events, found) = channel();
		watch(&event_loop, found, |state, found| {
			if let Some(windows) = &mut state.windows {
				windows.found_icon(found);
			}
		})?;
		Some(icons::start(events))
	} else {
		None
	};
	let mut state = State::new(event_loop.handle(), opts.size, icons, &opts.gpu)?;

	let _socket = if let Some(path) = &opts.windows {
		let (events, from_links) = channel();
		watch(&event_loop, from_links, |state, (link, event)| {
			state.link_event(link, event);
		})?;
		link::listen(path, events).with_context(|| format!("listening on {}", path.display()))?
	} else {
		let path = opts.vnc.as_ref().expect("required by clap");
		let (events, from_viewers) = channel();
		watch(&event_loop, from_viewers, |state, (viewer, event)| {
			state.viewer_event(viewer, event);
		})?;
		rfb::listen(path, opts.size, events)
			.with_context(|| format!("listening on {}", path.display()))?
	};
	info!(display = ?state.socket_name, "ready");

	if let Some((program, args)) = opts.command.split_first() {
		let mut child = Command::new(program)
			.args(args)
			.env("WAYLAND_DISPLAY", &state.socket_name)
			.env_remove("WAYLAND_SOCKET")
			.env_remove("DISPLAY")
			.spawn()
			.with_context(|| format!("starting {}", program.display()))?;
		let signal = event_loop.get_signal();
		std::thread::spawn(move || {
			let _ = child.wait();
			signal.stop();
			signal.wakeup();
		});
	} else {
		match own_directory {
			Some(directory) => println!("{}", directory.join(&state.socket_name).display()),
			None => println!("{}", state.socket_name.display()),
		}
	}

	event_loop.run(None::<Duration>, &mut state, |state| {
		state.update_constraint();
		let _ = state.display.flush_clients();
	})?;
	Ok(())
}
