use std::borrow::Cow;
use std::io;
use std::os::unix::net::UnixStream;

use remowt_ui_prompt::{Prompt, Prompter, Source};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::{debug, error};

use crate::consent::{CHOICES, Choice, Use};
use crate::{Events, Incoming};

fn question(what: Use) -> (Prompt, [&'static str; CHOICES]) {
	let (message, explicit) = match what {
		Use::Paste => (
			"Allow the remote to read your clipboard?",
			"Only with Ctrl+Shift+V",
		),
		Use::Copy => (
			"Allow the remote to replace your clipboard?",
			"Only with Ctrl+Shift+C",
		),
	};
	let prompt = Prompt::new("Clipboard")
		.message(message)
		.source(Source(Cow::Borrowed("clipboard")));
	let answers = [
		"No",
		"Yes",
		"Yes for 5 minutes",
		"Yes until disconnect",
		explicit,
	];
	(prompt, answers)
}

/// Asks the user, one question at a time, and sends the answers to the windows.
pub(crate) fn start(
	prompter: impl Prompter + 'static,
	events: Events,
) -> io::Result<UnboundedSender<Use>> {
	let (questions, mut asked) = unbounded_channel();
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()?;
	std::thread::spawn(move || {
		runtime.block_on(async {
			while let Some(what) = asked.recv().await {
				let (prompt, answers) = question(what);
				let answer = match prompter.prompt_enum(&prompt, &answers).await {
					Ok(answer) => Some(answer),
					Err(e) => {
						debug!("asking about the clipboard failed: {e}");
						None
					}
				};
				let choice = Choice::from_answer(answer);
				if !events.send(Incoming::Answer(what, choice)) {
					return;
				}
			}
		});
	});
	Ok(questions)
}

pub(crate) fn wake(mut to: &UnixStream) -> bool {
	use std::io::Write as _;

	match to.write(&[0]) {
		Err(e) if e.kind() != io::ErrorKind::WouldBlock => {
			error!("waking the windows failed: {e}");
			false
		}
		_ => true,
	}
}
