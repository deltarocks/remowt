use std::env;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use remowt_link_shared::{Address, BifConfig, gateway};
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::bifrost::PromptEndpointsClient;
use crate::desktop::DesktopPrompter;
use crate::terminal::TerminalPrompter;
use crate::{Error, Prompt, Prompter, Result, failed};

/// Names one way of [`AutoPrompter`] to ask, which is then the only one: `agent`, `desktop` or
/// `terminal`.
pub const PROMPT_ENV: &str = "REMOWT_PROMPT";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
enum Way {
	Remote(PromptEndpointsClient<BifConfig>),
	Desktop(DesktopPrompter),
	Terminal(TerminalPrompter),
}

/// Asks where the user is: through the agent that the process runs under, on the desktop, or in the
/// terminal. A way that can't show a prompt leaves it to the next one.
#[derive(Clone)]
pub struct AutoPrompter {
	ways: Arc<[Way]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
	Agent,
	Daemon,
	Desktop,
	Terminal,
}

struct Surroundings<'a> {
	wanted: Option<&'a str>,
	agent: bool,
	desktop: bool,
	terminal: bool,
}

fn places(around: &Surroundings<'_>) -> Vec<Place> {
	match around.wanted {
		Some("agent") => return vec![Place::Agent],
		Some("desktop") => return vec![Place::Daemon, Place::Desktop],
		Some("terminal") if around.terminal => return vec![Place::Terminal],
		Some("") | None => {}
		Some(other) => warn!("{PROMPT_ENV}={other} can't be used here, choosing where to ask"),
	}
	let mut out = Vec::new();
	if around.agent {
		out.push(Place::Agent);
	} else if around.desktop || !around.terminal {
		out.extend([Place::Daemon, Place::Desktop]);
	}
	if around.terminal {
		out.push(Place::Terminal);
	}
	out
}

impl AutoPrompter {
	/// For a program that reads the keys of its terminal itself.
	pub async fn new() -> Self {
		Self::choose(false).await
	}

	/// For a program that leaves the keys of its terminal to the prompt.
	pub async fn with_terminal() -> Self {
		Self::choose(true).await
	}

	async fn choose(terminal: bool) -> Self {
		let set = |name| env::var_os(name).is_some_and(|v| !v.is_empty());
		let wanted = env::var(PROMPT_ENV).ok();
		let places = places(&Surroundings {
			wanted: wanted.as_deref(),
			agent: set(gateway::SOCKET_ENV),
			desktop: set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET"),
			terminal,
		});
		let mut ways = Vec::new();
		for place in places {
			let socket = match place {
				Place::Agent => gateway::socket_path(),
				Place::Daemon => gateway::local_socket(),
				Place::Desktop => {
					ways.push(Way::Desktop(DesktopPrompter::default()));
					continue;
				}
				Place::Terminal => {
					ways.push(Way::Terminal(TerminalPrompter::default()));
					continue;
				}
			};
			match socket {
				Ok(path) => ways.extend(connect(&path).await.map(Way::Remote)),
				Err(e) => debug!("no socket to ask through: {e}"),
			}
		}
		Self { ways: ways.into() }
	}
}

async fn connect(path: &Path) -> Option<PromptEndpointsClient<BifConfig>> {
	match timeout(CONNECT_TIMEOUT, gateway::connect(path)).await {
		Ok(Ok(rpc)) => Some(PromptEndpointsClient::new(rpc.remote(Address::User))),
		Ok(Err(e)) => {
			debug!("can't ask through {}: {e}", path.display());
			None
		}
		Err(_) => {
			debug!("can't ask through {}: no answer", path.display());
			None
		}
	}
}

macro_rules! first_that_can {
	($ways:expr, |$way:ident| $ask:expr) => {{
		let mut reasons = Vec::new();
		for way in $ways.iter() {
			let result = match way {
				Way::Remote($way) => $ask,
				Way::Desktop($way) => $ask,
				Way::Terminal($way) => $ask,
			};
			match result {
				Err(Error::InputFailed(e)) => reasons.push(e.message),
				Err(e @ (Error::Rpc(_) | Error::Codec(_))) => reasons.push(e.to_string()),
				answered => return answered,
			}
		}
		if reasons.is_empty() {
			reasons.push("no agent answers".to_owned());
		}
		Err(failed(format!("nowhere to ask: {}", reasons.join("; "))))
	}};
}

impl Prompter for AutoPrompter {
	async fn prompt_enum(&self, prompt: &Prompt, variants: &[&str]) -> Result<u32> {
		first_that_can!(self.ways, |way| Prompter::prompt_enum(
			way, prompt, variants
		)
		.await)
	}

	async fn prompt_text(&self, prompt: &Prompt, echo: bool) -> Result<String> {
		first_that_can!(self.ways, |way| Prompter::prompt_text(way, prompt, echo)
			.await)
	}

	async fn display_text(&self, prompt: &Prompt, error: bool) -> Result<()> {
		first_that_can!(self.ways, |way| Prompter::display_text(way, prompt, error)
			.await)
	}
}

#[cfg(test)]
mod tests {
	use super::Place::{Agent, Daemon, Desktop, Terminal};
	use super::{Surroundings, places};

	#[test]
	fn asks_where_the_user_is() {
		let cases = [
			((None, true, true, true), vec![Agent, Terminal]),
			((None, false, true, true), vec![Daemon, Desktop, Terminal]),
			((None, false, false, true), vec![Terminal]),
			((None, true, true, false), vec![Agent]),
			((None, false, false, false), vec![Daemon, Desktop]),
			((Some("terminal"), true, true, true), vec![Terminal]),
			((Some("terminal"), true, true, false), vec![Agent]),
			((Some("desktop"), true, false, true), vec![Daemon, Desktop]),
			((Some("agent"), false, true, true), vec![Agent]),
			((Some("paper"), false, false, true), vec![Terminal]),
		];
		for ((wanted, agent, desktop, terminal), expected) in cases {
			let around = Surroundings {
				wanted,
				agent,
				desktop,
				terminal,
			};
			assert_eq!(
				places(&around),
				expected,
				"{wanted:?} {agent} {desktop} {terminal}"
			);
		}
	}
}
