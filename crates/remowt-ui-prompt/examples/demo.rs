use std::borrow::Cow;

use remowt_ui_prompt::desktop::DesktopPrompter;
use remowt_ui_prompt::{Prompt, Prompter, Source};

#[tokio::main(flavor = "current_thread")]
async fn main() {
	let prompter = DesktopPrompter::default();

	let gpg = Prompt::new("Sign")
		.message("Allow the remote to sign with your gpg key?")
		.detail("Key", "Yaroslav Bolyukin <iam@lach.pw>")
		.detail("Fingerprint", "A1B2 C3D4 E5F6 7890 1234 5678 9ABC DEF0")
		.source(Source(Cow::Borrowed("ssh host: build-01")))
		.source(Source(Cow::Borrowed("gpg")));
	let choice = prompter
		.prompt_enum(
			&gpg,
			&["No", "Yes", "Yes for 5 minutes", "Yes until disconnect"],
		)
		.await;
	println!("choice: {choice:?}");

	let polkit = Prompt::new("Password")
		.message("Authentication is required to switch the system profile.")
		.detail("Identity", "unix-user:lach")
		.source(Source(Cow::Borrowed("ssh host: build-01")))
		.source(Source(Cow::Borrowed("polkit daemon")));
	let text = prompter.prompt_text(&polkit, false).await;
	println!("text: {text:?}");

	let err = Prompt::new("Authentication failed")
		.message("The passphrase you entered was rejected by polkit-agent-helper-1.")
		.source(Source(Cow::Borrowed("ssh host: build-01")))
		.source(Source(Cow::Borrowed("polkit daemon")));
	let msg = prompter.display_text(&err, true).await;
	println!("message: {msg:?}");
}
