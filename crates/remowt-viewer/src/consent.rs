//! What a host may do with the clipboard, without the desktop around it.

use std::time::{Duration, Instant};

/// How long a single no counts. An application often asks several times for one paste.
const ONE_NO: Duration = Duration::from_secs(5);
/// How long a single yes counts. Longer, since some applications don't wait for the answer, so that
/// the user has to paste again.
const ONE_YES: Duration = Duration::from_secs(10);
const A_WHILE: Duration = Duration::from_secs(5 * 60);

pub(crate) const CHOICES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
	/// The host reads the user's clipboard.
	Paste,
	/// The host replaces the user's clipboard.
	Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Choice {
	No,
	Yes,
	ForAWhile,
	UntilDisconnect,
	ExplicitOnly,
}

impl Choice {
	/// Anything but a clear yes is a no.
	pub(crate) fn from_answer(answer: Option<u32>) -> Self {
		match answer {
			Some(1) => Self::Yes,
			Some(2) => Self::ForAWhile,
			Some(3) => Self::UntilDisconnect,
			Some(4) => Self::ExplicitOnly,
			_ => Self::No,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
	Allow,
	Refuse,
	/// The user has to be asked, and the request to wait.
	Ask,
	/// The user is being asked already.
	Wait,
}

#[derive(Clone, Copy)]
enum Rule {
	Ask,
	Allow { until: Option<Instant> },
	Refuse { until: Option<Instant> },
}

/// The permission for one [`Use`].
pub(crate) struct Consent {
	rule: Rule,
	explicit: bool,
	asking: bool,
}

impl Default for Consent {
	fn default() -> Self {
		Self {
			rule: Rule::Ask,
			explicit: false,
			asking: false,
		}
	}
}

impl Consent {
	/// The user pressed the shortcut for it.
	pub(crate) fn given(&mut self) {
		self.explicit = true;
	}

	/// What the user pressed the shortcut for is over.
	pub(crate) fn withdrawn(&mut self) {
		self.explicit = false;
	}

	pub(crate) fn is_asking(&self) -> bool {
		self.asking
	}

	pub(crate) fn request(&mut self, focused: bool, now: Instant) -> Decision {
		if self.asking {
			return Decision::Wait;
		}
		if !focused {
			return Decision::Refuse;
		}
		if self.explicit {
			return Decision::Allow;
		}
		let lasts = |until: Option<Instant>| until.is_none_or(|until| now < until);
		match self.rule {
			Rule::Allow { until } if lasts(until) => Decision::Allow,
			Rule::Refuse { until } if lasts(until) => Decision::Refuse,
			_ => {
				self.asking = true;
				Decision::Ask
			}
		}
	}

	pub(crate) fn answered(&mut self, choice: Choice, now: Instant) -> bool {
		self.asking = false;
		self.rule = match choice {
			Choice::No => Rule::Refuse {
				until: Some(now + ONE_NO),
			},
			Choice::Yes => Rule::Allow {
				until: Some(now + ONE_YES),
			},
			Choice::ForAWhile => Rule::Allow {
				until: Some(now + A_WHILE),
			},
			Choice::UntilDisconnect => Rule::Allow { until: None },
			Choice::ExplicitOnly => Rule::Refuse { until: None },
		};
		matches!(self.rule, Rule::Allow { .. })
	}
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, Instant};

	use super::{Choice, Consent, Decision};

	const MINUTE: Duration = Duration::from_secs(60);

	fn after(choice: Choice) -> (Consent, Instant) {
		let mut consent = Consent::default();
		let now = Instant::now();
		assert_eq!(consent.request(true, now), Decision::Ask);
		consent.answered(choice, now);
		(consent, now)
	}

	#[test]
	fn an_unfocused_window_is_refused_without_a_question() {
		let mut consent = Consent::default();
		consent.given();
		assert_eq!(consent.request(false, Instant::now()), Decision::Refuse);
	}

	#[test]
	fn one_question_is_asked_at_a_time() {
		let mut consent = Consent::default();
		let now = Instant::now();
		assert_eq!(consent.request(true, now), Decision::Ask);
		assert_eq!(consent.request(false, now), Decision::Wait);
		assert!(consent.answered(Choice::Yes, now));
		assert_eq!(consent.request(true, now), Decision::Allow);
	}

	#[test]
	fn answers_last_as_long_as_they_say() {
		for (choice, soon, in_a_minute, in_an_hour) in [
			(Choice::No, Decision::Refuse, Decision::Ask, Decision::Ask),
			(Choice::Yes, Decision::Allow, Decision::Ask, Decision::Ask),
			(
				Choice::ForAWhile,
				Decision::Allow,
				Decision::Allow,
				Decision::Ask,
			),
			(
				Choice::UntilDisconnect,
				Decision::Allow,
				Decision::Allow,
				Decision::Allow,
			),
			(
				Choice::ExplicitOnly,
				Decision::Refuse,
				Decision::Refuse,
				Decision::Refuse,
			),
		] {
			for (passed, expected) in [
				(Duration::from_secs(1), soon),
				(MINUTE, in_a_minute),
				(60 * MINUTE, in_an_hour),
			] {
				let (mut consent, then) = after(choice);
				let decision = consent.request(true, then + passed);
				assert_eq!(decision, expected, "{choice:?} after {passed:?}");
			}
		}
	}

	#[test]
	fn the_shortcut_works_whatever_was_answered() {
		for choice in [Choice::No, Choice::ExplicitOnly] {
			let (mut consent, now) = after(choice);
			consent.given();
			assert_eq!(consent.request(true, now), Decision::Allow);
			consent.withdrawn();
			assert_eq!(consent.request(true, now), Decision::Refuse);
		}
	}

	#[test]
	fn no_answer_is_a_no() {
		assert_eq!(Choice::from_answer(None), Choice::No);
		assert_eq!(Choice::from_answer(Some(0)), Choice::No);
		assert_eq!(Choice::from_answer(Some(9)), Choice::No);
	}
}
